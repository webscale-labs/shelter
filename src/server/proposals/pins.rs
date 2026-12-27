//! Pinned Shelter flake inputs on proposals (`agent-docs/combined-checks.md`, P1–P3).
//!
//! - [`list_pins`] reads the `flake.lock` at a proposal's head and says of each input that this
//!   server hosts where its commit is ([`locate`]): in trunk or a tag, in a proposal, in another
//!   bookmark, or nowhere. A project that the viewer can't read looks like one that doesn't exist.
//! - [`update_pin`] moves an input to the newest commit of the proposal that it pins, with a commit
//!   that the server signs ([`file_edit::save`]). The input's whole subtree in the lock file moves
//!   with it ([`lock_update::ShelterCommit::lock`]).
//! - [`run_due`] does that by itself after a merge, for each open proposal that pins the merged one.
//! - [`pins_unmerged`] tells whether a proposal of a merge set needs such an update before it can
//!   merge ([`super::links`]).
//!
//! # Updates after a merge
//!
//! A merge holds the lock of its project, and an update takes that of the dependent's project. With
//! both held, two merges in opposite directions would wait for each other forever. So a merge only
//! records in its transaction that an update is due (`pin_bumps`), and [`spawn_updater`] does it
//! with no lock held. A crash or a lost race leaves the row, and the update is tried again.
//!
//! An update moves a pin only forward, and only where the author would have:
//!
//! - The pinned change landed. After a part of a proposal merged, a pin of the rest stays.
//! - The proposal itself pins the commit; one that has the pin from its target gets it from there.
//! - The input is a direct one. A nested input comes with the lock file of the input above it, whose
//!   own update brings it here. So a chain of projects moves one level per merge, and of the
//!   proposals that one merge updates, the lower ones go first.
//! - The proposal's source is no protected bookmark and no target of other proposals, which move
//!   only with a review.
//! - The project allows updates without a person (`pin_updates_manual_only`) and commits signed by
//!   the server, and a private dependency allows the project as an input.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _,
    FromQueryResult, QueryFilter as _,
};
use serde::Deserialize;
use shelter_proto::pins::{LockedShelterInput, LockedShelterInputs, flake_lock_shelter_inputs};
use tokio::sync::Notify;
use treat::extract::Extract;

use super::file_edit::{self, FileEdit, SaveTo};
use super::merge;
use super::rows;
use super::service;
use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_shelter_pins;
use crate::server::entities::{project, proposal_link, proposal_merge_group, user};
use crate::server::enums::{
    ProjectVisibility, ProposalGroupState, ProposalLinkKind, ProposalSourceKind, ProposalState,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_edit::valid_name;
use crate::server::flake_lock::{self, LockTree};
use crate::server::lock_update::{self, ShelterCommit};
use crate::server::projects::{self, can_maintain};
use crate::server::query::statement;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, ProposalId, UserId};
use crate::server::visitors;

/// How often updates that failed or that a crash interrupted are looked for.
const POLL: Duration = Duration::from_secs(30);

/// How often an update after a merge is tried.
const MAX_ATTEMPTS: i64 = 8;

/// How long after a try the next one starts, doubled for each try.
const RETRY_MILLIS: i64 = 15_000;

/// Most inputs of one lock file that one commit updates.
const MAX_UPDATES: usize = 16;

/// Status of one Shelter-hosted Git input pinned in a proposal's `flake.lock`.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProposalPinStatus {
    /// Pinned commit is reachable from a bookmark or tag of the target project.
    Branch,
    /// Pinned commit is the head (or a current stack commit) of an open/draft proposal.
    OpenHead,
    /// Pinned commit is an older revision/version of an open/draft proposal.
    Stale,
    /// Pinned commit belonged to a proposal that merged under a newer commit (rebased or squashed).
    Merged,
    /// Pinned commit belongs to a closed proposal that will not merge.
    ClosedProposal,
    /// Pinned commit is in no bookmark, tag, or proposal and may disappear.
    Dangling,
    /// The viewer can't read the target project, or it doesn't exist.
    Hidden,
}

/// One Shelter-hosted Git input recognised in a proposal's `flake.lock`.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalPinEntry {
    /// Canonical input path inside `flake.lock`, e.g. `"api"` or `"api/core"`.
    pub input: String,
    /// Canonical Shelter project path (`owner/name`).
    pub project_path: String,
    /// Pinned 40-char commit ID in `flake.lock`.
    pub rev: String,
    pub status: ProposalPinStatus,
    pub proposal_number: Option<i64>,
    pub proposal_title: Option<String>,
    pub proposal_state: Option<ProposalState>,
    /// Recommended commit ID to update this pin to.
    pub target_commit_id: Option<String>,
    /// Optional `refs/heads/<bookmark>` recorded on update after merge.
    pub target_ref: Option<String>,
    /// Whether the viewer can have the server update this pin to `target_commit_id`.
    pub can_update: bool,
    /// The command that updates it to `target_commit_id`, for a viewer who has to push the update,
    /// since the project takes only changes that users sign.
    pub update_command: Option<String>,
    /// Whether this proposal already has a `depends_on` link to the pinned proposal.
    pub has_depends_on_link: bool,
    /// Non-blocking warning text, if any.
    pub warning: Option<String>,
    /// Human-readable summary matching `agent-docs/combined-checks.md`.
    pub summary: String,
}

/// All Shelter pins of a proposal, returned by `GET proposals/{n}/pins` and `proposal_pins`.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalPinsView {
    pub pins: Vec<ProposalPinEntry>,
    /// What is wrong with the list, e.g. that it is too long; each pin has its own.
    pub warnings: Vec<String>,
    pub manual_only: bool,
}

/// JSON request body for `POST proposals/{n}/pins/update`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateProposalPinBody {
    /// Input path inside `flake.lock` (e.g. `"api"` or `"api/core"`).
    pub input: String,
}

/// Result of `POST proposals/{n}/pins/update` and `update_proposal_pin`.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateProposalPinResult {
    pub input: String,
    /// Commit ID of the bump commit written onto the proposal.
    pub commit_id: String,
    /// New pinned commit ID written into `flake.lock`.
    pub new_rev: String,
}

/// Creates the tables of the updates that are due, and of what the open proposals pin.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        // `requested` counts the merges, so that a run settles only those that it saw.
        "CREATE TABLE IF NOT EXISTS pin_bumps (
             proposal_id TEXT PRIMARY KEY REFERENCES proposals (id) ON DELETE CASCADE,
             requested INTEGER NOT NULL DEFAULT 1,
             attempts INTEGER NOT NULL DEFAULT 0,
             next_at INTEGER NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        // `projects` is a JSON array of the paths that the `flake.lock` at `head_commit_id` pins.
        "CREATE TABLE IF NOT EXISTS proposal_lock_pins (
             proposal_id TEXT PRIMARY KEY REFERENCES proposals (id) ON DELETE CASCADE,
             head_commit_id TEXT NOT NULL,
             projects TEXT NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    Ok(())
}

// ---------- Where a pinned commit is ----------

/// The `flake.lock` of a commit; `None` if there is none.
async fn read_lock(
    state: &AppState,
    path: &ProjectPath,
    commit: &str,
) -> ApiResult<Option<String>> {
    let snapshot = state.registry.snapshot(path).await?;
    let commit = rows::commit_id(commit)?;
    let read = flake_lock::read_text(&snapshot, &commit, "flake.lock").await;
    read.map_err(|err| ApiError::bad_request("unreadable_file", format!("{err:#}")))
}

/// The inputs that this server hosts, of the lock file `text`.
async fn inputs_of(
    state: &AppState,
    text: String,
) -> ApiResult<Result<LockedShelterInputs, String>> {
    let origin = state.auth_runtime.origin.clone();
    tokio::task::spawn_blocking(move || flake_lock_shelter_inputs(&text, &origin))
        .await
        .map_err(ApiError::internal)
}

async fn latest_proposal_head(
    db: &DatabaseConnection,
    proposal_id: &ProposalId,
) -> ApiResult<Option<String>> {
    let latest = rows::latest_revision(db, proposal_id).await?;
    Ok(latest.map(|revision| revision.head_commit_id))
}

/// A project that a lock file names.
struct Target {
    row: project::Model,
    snapshot: Snapshot,
}

impl Target {
    /// The project of `row`; `None` if its path is broken.
    async fn load(state: &AppState, row: project::Model) -> ApiResult<Option<Self>> {
        let Some(path) = ProjectPath::parse(&row.path) else {
            return Ok(None);
        };
        let snapshot = state.registry.snapshot(&path).await?;
        Ok(Some(Self { row, snapshot }))
    }
}

/// Where a commit of a project is.
enum Location {
    /// In trunk or a tag.
    Trunk,
    Proposal(Pinned),
    /// In another bookmark, but in no proposal.
    Bookmark,
    /// Nowhere, so it may disappear.
    Nowhere,
}

/// The proposal that a pinned commit belongs to.
#[derive(Clone, Debug)]
struct Pinned {
    proposal_id: ProposalId,
    number: i32,
    title: String,
    state: ProposalState,
    status: ProposalPinStatus,
    /// The commit that replaced the pinned one.
    newer: Option<String>,
    /// The bookmark that the proposal merges into.
    to_bookmark: String,
}

async fn locate(db: &DatabaseConnection, target: &Target, rev: &str) -> ApiResult<Location> {
    let snapshot = &target.snapshot;
    let id = rows::commit_id(rev)?;
    let change = match snapshot.commit(&id).await {
        Ok(commit) => commit.change_id.reverse_hex(),
        Err(err) if err.status.is_server_error() => return Err(err),
        // The project doesn't have the commit, but a merged proposal may have had it.
        Err(_) => {
            let found = headed_by(db, &target.row.id, rev).await?;
            return Ok(found.map_or(Location::Nowhere, Location::Proposal));
        }
    };
    if snapshot.is_in_trunk_or_tag(&id).await? {
        return Ok(Location::Trunk);
    }
    if let Some(found) = in_proposal(db, target, &id, &change).await? {
        return Ok(Location::Proposal(found));
    }
    if snapshot.is_in_bookmark_or_tag(&id).await? {
        return Ok(Location::Bookmark);
    }
    Ok(Location::Nowhere)
}

/// The proposal that the commit `id` with the change ID `change` belongs to: one that landed the
/// change, or that has or had the commit in its stack. An open proposal goes before a closed one.
async fn in_proposal(
    db: &DatabaseConnection,
    target: &Target,
    id: &CommitId,
    change: &str,
) -> ApiResult<Option<Pinned>> {
    #[derive(FromQueryResult)]
    struct Landed {
        proposal_id: ProposalId,
        number: i32,
        title: String,
        state: ProposalState,
        to_bookmark: String,
        landed: String,
    }
    let rev = id.hex();
    let landed = Landed::find_by_statement(statement(
        "SELECT q.id AS proposal_id, w.scoped_id AS number, q.name AS title, q.state,
                q.to_bookmark, g.merged_head_commit_id AS landed
         FROM proposal_merge_groups g
         JOIN proposals q ON q.id = g.proposal_id
         JOIN work_items w ON w.id = q.work_item_id
         WHERE w.project_id = ?1 AND g.state = 'merged' AND g.merged_head_commit_id IS NOT NULL
         AND EXISTS (SELECT 1 FROM json_each(g.merged_change_ids) WHERE value = ?2)
         ORDER BY g.merged_at DESC, g.merge_order DESC LIMIT 1",
        [target.row.id.as_str().into(), change.into()],
    ))
    .one(db)
    .await?;
    if let Some(found) = landed {
        let newer = Some(found.landed).filter(|landed| !landed.eq_ignore_ascii_case(&rev));
        return Ok(Some(Pinned {
            proposal_id: found.proposal_id,
            number: found.number,
            title: found.title,
            state: found.state,
            status: match newer {
                Some(_) => ProposalPinStatus::Merged,
                None => ProposalPinStatus::Branch,
            },
            newer,
            to_bookmark: found.to_bookmark,
        }));
    }
    let head = headed_by(db, &target.row.id, &rev).await?;
    if let Some(found) = &head
        && rows::ACTIVE.contains(&found.state)
    {
        return Ok(head);
    }
    Ok(in_stack(db, target, id, change).await?.or(head))
}

/// The proposal of `project` with a revision whose head is `rev`: preferably an open one, then a
/// merged one, then the newest.
async fn headed_by(
    db: &DatabaseConnection,
    project: &ProjectId,
    rev: &str,
) -> ApiResult<Option<Pinned>> {
    #[derive(FromQueryResult)]
    struct Headed {
        proposal_id: ProposalId,
        number: i32,
        title: String,
        state: ProposalState,
        to_bookmark: String,
        head: String,
        landed: Option<String>,
    }
    let found = Headed::find_by_statement(statement(
        "SELECT q.id AS proposal_id, w.scoped_id AS number, q.name AS title, q.state,
                q.to_bookmark, latest.head_commit_id AS head,
                (SELECT g.merged_head_commit_id FROM proposal_merge_groups g
                 WHERE g.proposal_id = q.id AND g.state = 'merged'
                 ORDER BY g.merge_order DESC LIMIT 1) AS landed
         FROM proposal_revisions r
         JOIN proposals q ON q.id = r.proposal_id
         JOIN work_items w ON w.id = q.work_item_id
         JOIN proposal_revisions latest ON latest.proposal_id = q.id AND latest.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
         WHERE w.project_id = ?1 AND r.head_commit_id = ?2
         ORDER BY CASE q.state WHEN 'closed' THEN 2 WHEN 'merged' THEN 1 ELSE 0 END,
             w.scoped_id DESC LIMIT 1",
        [project.as_str().into(), rev.into()],
    ))
    .one(db)
    .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    let other = |commit: Option<String>| commit.filter(|other| !other.eq_ignore_ascii_case(rev));
    let (status, newer) = match found.state {
        ProposalState::Draft | ProposalState::Open => match other(Some(found.head)) {
            Some(head) => (ProposalPinStatus::Stale, Some(head)),
            None => (ProposalPinStatus::OpenHead, None),
        },
        ProposalState::Merged => match other(found.landed) {
            Some(landed) => (ProposalPinStatus::Merged, Some(landed)),
            None => (ProposalPinStatus::Branch, None),
        },
        ProposalState::Closed => (ProposalPinStatus::ClosedProposal, None),
    };
    Ok(Some(Pinned {
        proposal_id: found.proposal_id,
        number: found.number,
        title: found.title,
        state: found.state,
        status,
        newer,
        to_bookmark: found.to_bookmark,
    }))
}

/// The open proposal whose current stack has the commit `id`, or another version of it with the
/// same change ID.
async fn in_stack(
    db: &DatabaseConnection,
    target: &Target,
    id: &CommitId,
    change: &str,
) -> ApiResult<Option<Pinned>> {
    #[derive(FromQueryResult)]
    struct Stack {
        proposal_id: ProposalId,
        number: i32,
        title: String,
        state: ProposalState,
        to_bookmark: String,
        base: String,
        head: String,
    }
    let mut stacks = Stack::find_by_statement(statement(
        "SELECT q.id AS proposal_id, w.scoped_id AS number, q.name AS title, q.state,
                q.to_bookmark, r.base_commit_id AS base, r.head_commit_id AS head
         FROM proposals q
         JOIN work_items w ON w.id = q.work_item_id
         JOIN proposal_revisions r ON r.proposal_id = q.id AND r.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
         WHERE w.project_id = ? AND q.state IN ('draft', 'open')
         ORDER BY w.scoped_id DESC",
        [target.row.id.as_str().into()],
    ))
    .all(db)
    .await?;
    if stacks.is_empty() {
        return Ok(None);
    }
    // The commit itself first, then the visible ones with its change ID.
    let mut versions = vec![id.clone()];
    let visible = format!("change_id({change})");
    match target
        .snapshot
        .evaluate(&visible, 0, 8)
        .await
        .map_err(ApiError::from)
    {
        Ok(page) => versions.extend(page.items.into_iter().map(|commit| commit.id)),
        Err(err) if err.status.is_server_error() => return Err(err),
        // The change has no visible commit.
        Err(_) => {}
    }
    let ends = (stacks.iter())
        .map(|stack| Ok((rows::commit_id(&stack.base)?, rows::commit_id(&stack.head)?)))
        .collect::<ApiResult<Vec<_>>>()?;
    let found = target
        .snapshot
        .with_repo(move |repo| {
            let index = repo.index();
            let has = |id: &CommitId| index.has_id(id).map_err(jj_err);
            let above = |a: &CommitId, b: &CommitId| {
                futures::executor::block_on(index.is_ancestor(a, b)).map_err(jj_err)
            };
            for version in &versions {
                if !has(version)? {
                    continue;
                }
                for (at, (base, head)) in ends.iter().enumerate() {
                    if has(base)? && has(head)? && above(version, head)? && !above(version, base)? {
                        return Ok(Some((at, version.clone())));
                    }
                }
            }
            Ok::<_, ApiError>(None)
        })
        .await??;
    Ok(found.map(|(at, version)| {
        let stack = stacks.swap_remove(at);
        let newer = Some(version).filter(|version| version != id);
        Pinned {
            proposal_id: stack.proposal_id,
            number: stack.number,
            title: stack.title,
            state: stack.state,
            status: match newer {
                Some(_) => ProposalPinStatus::Stale,
                None => ProposalPinStatus::OpenHead,
            },
            newer: newer.map(|version| version.hex()),
            to_bookmark: stack.to_bookmark,
        }
    }))
}

// ---------- The pins of a proposal ----------

/// What the viewer may do with the pins of a proposal.
struct Rights {
    /// They may write to the proposal, and it is open.
    edits: bool,
    /// The project takes commits that the server signs.
    web_commits: bool,
}

/// Lists and classifies every Shelter-hosted Git input pinned in proposal `#number`'s `flake.lock`.
pub async fn list_pins(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalPinsView> {
    let row = service::find_row(state, path, number).await?;
    let consumer = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::not_found("project_not_found", "project not found"))?;
    let mut view = ProposalPinsView {
        pins: Vec::new(),
        warnings: Vec::new(),
        manual_only: consumer.pin_updates_manual_only,
    };
    let Some(head) = latest_proposal_head(&state.db, &row.proposal.id).await? else {
        return Ok(view);
    };
    let Some(lock) = read_lock(state, path, &head).await? else {
        return Ok(view);
    };
    let found = match inputs_of(state, lock).await? {
        Ok(found) => found,
        Err(problem) => {
            view.warnings.push(format!("flake.lock {problem}"));
            return Ok(view);
        }
    };
    if found.more {
        let more = "flake.lock has more inputs of this server than are shown";
        view.warnings.push(more.to_owned());
    }
    if found.inputs.is_empty() {
        return Ok(view);
    }

    let edits = match caller.filter(|_| row.is_active()) {
        Some(user) => {
            row.proposal.author_id == user.id || can_maintain(&state.db, &consumer.id, user).await?
        }
        None => false,
    };
    let rights = Rights {
        edits,
        web_commits: projects::merge_rules(&state.db, &consumer)
            .await?
            .web_commits(),
    };
    let dependencies: HashSet<ProposalId> = proposal_link::Entity::find()
        .filter(proposal_link::Column::FromProposalId.eq(row.proposal.id.clone()))
        .filter(proposal_link::Column::Kind.eq(ProposalLinkKind::DependsOn))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|link| link.to_proposal_id)
        .collect();
    let mut targets: HashMap<String, Option<(Target, bool)>> = HashMap::new();
    for input in &found.inputs {
        if !targets.contains_key(&input.project_path) {
            let caller = caller.map(|user| &user.id);
            let found = access::find(&state.db, caller, &input.project_path).await?;
            let target = match found {
                Some(row) => {
                    let allowed =
                        ci_shelter_pins::consumer_allowed_private_target(state, &consumer.id, &row);
                    let allowed = allowed.await?;
                    let target = Target::load(state, row).await?;
                    target.map(|target| (target, allowed))
                }
                None => None,
            };
            targets.insert(input.project_path.clone(), target);
        }
        let entry = match targets.get(&input.project_path) {
            Some(Some((target, allowed))) => {
                classify(state, target, *allowed, input, &rights, &dependencies).await?
            }
            _ => hidden(input),
        };
        view.pins.push(entry);
    }
    Ok(view)
}

fn entry(
    input: &LockedShelterInput,
    status: ProposalPinStatus,
    summary: String,
) -> ProposalPinEntry {
    ProposalPinEntry {
        input: input.path.join("/"),
        project_path: input.project_path.clone(),
        rev: input.rev.clone(),
        status,
        proposal_number: None,
        proposal_title: None,
        proposal_state: None,
        target_commit_id: None,
        target_ref: None,
        can_update: false,
        update_command: None,
        has_depends_on_link: false,
        warning: None,
        summary,
    }
}

/// An input of a project that the viewer can't read, or that doesn't exist. Which one it is, they
/// must not learn.
fn hidden(input: &LockedShelterInput) -> ProposalPinEntry {
    let summary = format!(
        "Pins {}, which doesn't exist or which you can't see",
        input.project_path
    );
    entry(input, ProposalPinStatus::Hidden, summary)
}

/// Describes `input` of a project that the viewer can read. `allowed` says whether the consumer may
/// have its commits.
async fn classify(
    state: &AppState,
    target: &Target,
    allowed: bool,
    input: &LockedShelterInput,
    rights: &Rights,
    dependencies: &HashSet<ProposalId>,
) -> ApiResult<ProposalPinEntry> {
    let path = &target.row.path;
    let ordinary = |status| {
        entry(
            input,
            status,
            format!("Pins {path} at {}", short_sha(&input.rev)),
        )
    };
    let pinned = match locate(&state.db, target, &input.rev).await? {
        Location::Trunk | Location::Bookmark => return Ok(ordinary(ProposalPinStatus::Branch)),
        Location::Nowhere => {
            let summary = format!("Pins {path} at {}", short_sha(&input.rev));
            let mut entry = entry(input, ProposalPinStatus::Dangling, summary);
            entry.warning =
                Some("This commit is in no bookmark, tag, or proposal and may disappear".into());
            return Ok(entry);
        }
        Location::Proposal(pinned) => pinned,
    };
    let reference = format!("{path}#{}", pinned.number);
    let mut entry = ordinary(pinned.status);
    match pinned.status {
        ProposalPinStatus::OpenHead => {
            entry.summary = format!("Pins {reference} (unmerged)");
            entry.warning = Some("The pinned commit may change if it is rebased".into());
        }
        ProposalPinStatus::Stale => {
            entry.summary = format!("Pins an older version of {reference}");
            entry.warning = Some("Update the pin to test the latest revision".into());
        }
        ProposalPinStatus::Merged => {
            let landed = pinned.newer.as_deref().map_or("?", short_sha);
            entry.summary = format!("{reference} merged as {landed}");
            entry.warning = Some("Update the pin to the merged commit".into());
            entry.target_ref = Some(format!("refs/heads/{}", pinned.to_bookmark));
        }
        ProposalPinStatus::ClosedProposal => {
            entry.summary = format!("Pins {reference} (closed)");
            entry.warning = Some("The proposal was closed and will not merge".into());
        }
        ProposalPinStatus::Branch | ProposalPinStatus::Dangling | ProposalPinStatus::Hidden => {}
    }
    if let Some(newer) = &pinned.newer {
        if input.fixed {
            entry.warning =
                Some("flake.nix names the pinned commit itself, so change it there".into());
        } else if rights.edits && allowed && rights.web_commits {
            entry.can_update = true;
        } else if rights.edits && allowed && !input.path.iter().all(|name| valid_name(name)) {
            // The author of the proposal chose the name, and others paste the command into a shell.
            entry.warning =
                Some("Nix can't update an input with this name, so rename it in flake.nix".into());
        } else if rights.edits && allowed {
            let origin = state.auth_runtime.origin.trim_end_matches('/');
            entry.update_command = Some(match pinned.status {
                ProposalPinStatus::Merged => format!("nix flake update {}", entry.input),
                _ => format!(
                    "nix flake lock --override-input {} 'git+{origin}/{path}.git?rev={newer}'",
                    entry.input
                ),
            });
        }
    }
    entry.has_depends_on_link = dependencies.contains(&pinned.proposal_id);
    entry.proposal_number = Some(i64::from(pinned.number));
    entry.proposal_title = Some(pinned.title);
    entry.proposal_state = Some(pinned.state);
    entry.target_commit_id = pinned.newer;
    Ok(entry)
}

fn short_sha(s: &str) -> &str {
    s.get(..8).unwrap_or(s)
}

// ---------- Updating pins ----------

/// Updates one pinned Shelter input (`input`, e.g. `"api"` or `"api/core"`) in proposal `#number`'s
/// `flake.lock` by writing a server-signed commit onto the proposal through [`file_edit::save`].
pub async fn update_pin(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    input: &str,
) -> ApiResult<UpdateProposalPinResult> {
    let input = input.trim();
    if input.is_empty() {
        return Err(ApiError::bad_request(
            "bad_input",
            "input name cannot be empty",
        ));
    }
    let row = service::find_row(state, path, number).await?;
    if !row.is_active() {
        return Err(ApiError::conflict(
            "proposal_not_open",
            format!("proposal #{number} is no longer open"),
        ));
    }
    let consumer = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::not_found("project_not_found", "project not found"))?;
    let is_author = row.proposal.author_id == caller.id;
    if !is_author && !can_maintain(&state.db, &consumer.id, caller).await? {
        return Err(ApiError::forbidden(
            "Only the proposal author or a project maintainer can update its pins",
        ));
    }

    let view = list_pins(state, Some(caller), path, number).await?;
    let Some(pin) = view.pins.into_iter().find(|pin| pin.input == input) else {
        return Err(ApiError::not_found(
            "pin_not_found",
            format!("no Shelter flake.lock input named {input:?}"),
        ));
    };
    let Some(newer) = &pin.target_commit_id else {
        return Err(ApiError::conflict(
            "pin_up_to_date",
            format!("input {input:?} has no newer revision or merged commit to update to"),
        ));
    };
    if let Some(command) = &pin.update_command {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "{path} takes only changes signed with a user's own key; run `{command}`, then \
                 push the change"
            ),
        ));
    }
    let target = access::find(&state.db, &caller.id, &pin.project_path).await?;
    let target = target.ok_or_else(|| ApiError::project_not_found(&pin.project_path))?;
    let consumer = Consumer {
        row: &consumer,
        path,
        proposal: &row,
    };
    let update = PinUpdate {
        path: input.split('/').map(str::to_owned).collect(),
        commit: rows::commit_id(newer)?,
        landed: pin
            .target_ref
            .as_deref()
            .and_then(|name| name.strip_prefix("refs/heads/"))
            .map(str::to_owned),
    };
    let number = pin.proposal_number;
    let commit_id = consumer
        .write(state, &caller.id, &target, &[update], number)
        .await?;
    Ok(UpdateProposalPinResult {
        input: input.to_owned(),
        commit_id,
        new_rev: newer.clone(),
    })
}

/// A proposal whose lock file is updated.
struct Consumer<'a> {
    row: &'a project::Model,
    path: &'a ProjectPath,
    proposal: &'a rows::Row,
}

/// An input to move to another commit.
struct PinUpdate {
    path: Vec<String>,
    commit: CommitId,
    /// The bookmark that the commit landed on.
    landed: Option<String>,
}

/// Whether everyone who can read `consumer` can read `target`, so that its history may name a
/// proposal of it.
async fn may_name(
    db: &DatabaseConnection,
    consumer: &project::Model,
    target: &project::Model,
) -> Result<bool, DbErr> {
    let visibility = async |row: &project::Model| {
        // A subproject follows its parent.
        let parent = match &row.parent_id {
            Some(parent) => project::Entity::find_by_id(parent.clone()).one(db).await?,
            None => None,
        };
        Ok::<_, DbErr>(parent.map_or(row.visibility, |parent| parent.visibility))
    };
    Ok(match visibility(target).await? {
        ProjectVisibility::Public => true,
        ProjectVisibility::Members => visibility(consumer).await? != ProjectVisibility::Public,
        ProjectVisibility::Private => false,
    })
}

impl Consumer<'_> {
    /// Writes one commit with all of `updates`, which are inputs of the project `target`, onto the
    /// proposal as `actor`. Gives its ID. `number` is the proposal of `target` that they pin.
    async fn write(
        &self,
        state: &AppState,
        actor: &UserId,
        target: &project::Model,
        updates: &[PinUpdate],
        number: Option<i64>,
    ) -> ApiResult<String> {
        if !ci_shelter_pins::consumer_allowed_private_target(state, &self.row.id, target).await? {
            return Err(ApiError::forbidden(ci_shelter_pins::PRIVATE_INPUT_DENIED));
        }
        let proposal = &self.proposal.proposal;
        let head = latest_proposal_head(&state.db, &proposal.id)
            .await?
            .ok_or_else(|| {
                ApiError::conflict("proposal_missing_head", "proposal has no revision")
            })?;
        let base = rows::commit_id(&head)?;
        let snapshot = state.registry.snapshot(self.path).await?;
        let read = async |name: &str| {
            let text = flake_lock::read_text(&snapshot, &base, name).await;
            text.map_err(|err| ApiError::bad_request("unreadable_file", format!("{err:#}")))
        };
        let lock = read("flake.lock").await?;
        let lock = lock.ok_or_else(|| {
            ApiError::not_found("missing_flake_lock", "proposal has no flake.lock")
        })?;
        let overrides = lock_update::overrides(read("flake.nix").await?.as_deref()).await;

        let target = Target::load(state, target.clone())
            .await?
            .ok_or_else(|| ApiError::internal("invalid target project path"))?;
        let mut commits: BTreeMap<CommitId, ShelterCommit<'_>> = BTreeMap::new();
        for update in updates {
            if !commits.contains_key(&update.commit) {
                let commit = ShelterCommit::at(&target.snapshot, update.commit.clone());
                let commit = commit.await.map_err(ApiError::internal)?;
                commits.insert(update.commit.clone(), commit);
            }
        }
        let failed =
            |err: anyhow::Error| ApiError::bad_request("lock_rewrite_failed", format!("{err:#}"));
        let tree = flake_lock::background(move || LockTree::parse(&lock)).await;
        let mut tree = tree.map_err(failed)?;
        for update in updates {
            let commit = &commits[&update.commit];
            let landed = update.landed.as_deref();
            let locked = commit.lock(state, &mut tree, &update.path, overrides.as_ref(), landed);
            locked.await.map_err(failed)?;
        }
        let contents = flake_lock::background(move || tree.text()).await;
        let contents = contents.map_err(failed)?;

        let named = may_name(&state.db, self.row, &target.row).await?;
        let reference = match number.filter(|_| named) {
            Some(number) => format!(" ({}#{number})", target.row.path),
            None => String::new(),
        };
        let inputs: Vec<String> = updates.iter().map(|update| update.path.join("/")).collect();
        let revs: Vec<String> = commits.keys().map(|commit| commit.hex()).collect();
        let to: Vec<&str> = revs.iter().map(|rev| short_sha(rev)).collect();
        let message = format!(
            "chore(nix): update {} {} to {}{reference}",
            inputs.join(", "),
            if updates.len() == 1 { "pin" } else { "pins" },
            to.join(", "),
        );
        let key = format!(
            "pin-update:{}:{head}:{}:{}",
            proposal.id.as_str(),
            inputs.join(","),
            revs.join(",")
        );
        let edit = FileEdit {
            file: RepoPathBuf::from_internal_string("flake.lock").map_err(ApiError::internal)?,
            base,
            contents,
            more: Vec::new(),
            message,
            key,
            updater: false,
        };
        let to = SaveTo::Proposal {
            number: self.proposal.number,
            to: proposal.to_bookmark.clone(),
        };
        let saved = file_edit::save(state, actor, self.path, edit, to).await?;
        Ok(saved.commit_id.hex())
    }
}

// ---------- Updates after a merge ----------

/// Wakes [`spawn_updater`].
static DUE: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Records that proposals which pin commits of `merged`, of which some groups just merged, are due
/// for an update. Call [`wake`] once `db` committed it.
pub(super) async fn request<C: ConnectionTrait>(db: &C, merged: &ProposalId) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "INSERT INTO pin_bumps (proposal_id, next_at) VALUES (?, ?)
         ON CONFLICT (proposal_id) DO UPDATE
         SET requested = requested + 1, attempts = 0, next_at = excluded.next_at",
        [merged.as_str().into(), now_millis().into()],
    ))
    .await?;
    Ok(())
}

pub(super) fn wake() {
    DUE.notify_one();
}

/// Does the updates that are due, as they come.
pub fn spawn_updater(state: AppState) {
    let background = state.background.clone();
    background.clone().spawn(async move {
        while !background.is_stopping() {
            if let Err(err) = run_due(&state, now_millis()).await {
                tracing::warn!("updating pins after merges failed: {err}");
            }
            let due = tokio::time::timeout(POLL, DUE.notified());
            background.until_stop(due).await;
        }
    });
}

/// Does the updates that are due at `now`. One that fails is due again later, up to
/// [`MAX_ATTEMPTS`] times, also if the server stops in the middle of it.
pub(crate) async fn run_due(state: &AppState, now: i64) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Due {
        proposal_id: ProposalId,
        requested: i64,
        attempts: i64,
    }
    let db = &state.db;
    loop {
        let due = Due::find_by_statement(statement(
            "SELECT proposal_id, requested, attempts FROM pin_bumps WHERE next_at <= ?
             ORDER BY next_at LIMIT 1",
            [now.into()],
        ))
        .one(db)
        .await?;
        let Some(Due {
            proposal_id,
            requested,
            attempts,
        }) = due
        else {
            return Ok(());
        };
        let of = [proposal_id.as_str().into(), requested.into()];
        let settle = async || {
            let sql = "DELETE FROM pin_bumps WHERE proposal_id = ? AND requested = ?";
            db.execute_raw(statement(sql, of.clone())).await
        };
        if attempts >= MAX_ATTEMPTS {
            tracing::error!(proposal = %proposal_id, "giving up on updating the pins of a merged proposal");
            settle().await?;
            continue;
        }
        // Counted before the try, so that one that brings the server down ends, too.
        let next = now.max(now_millis()) + (RETRY_MILLIS << attempts);
        db.execute_raw(statement(
            "UPDATE pin_bumps SET attempts = attempts + 1, next_at = ?
             WHERE proposal_id = ? AND requested = ?",
            [next.into(), of[0].clone(), of[1].clone()],
        ))
        .await?;
        match update_dependents(state, &proposal_id).await {
            Ok(true) => {
                settle().await?;
            }
            Ok(false) => {}
            Err(err) => {
                tracing::warn!(proposal = %proposal_id, "updating the pins of a merged proposal failed: {err}");
            }
        }
    }
}

/// An open proposal that pins a project.
#[derive(FromQueryResult)]
struct Dependent {
    proposal_id: ProposalId,
    project_id: ProjectId,
    path: String,
    /// The paths that its lock file pins, as a JSON array.
    projects: String,
}

/// Brings `proposal_lock_pins` up to date, which only reads the lock files of proposals that changed
/// since the last time.
async fn index_open_proposals(state: &AppState) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Changed {
        proposal_id: ProposalId,
        path: String,
        head: String,
    }
    let db = &state.db;
    db.execute_raw(statement(
        "DELETE FROM proposal_lock_pins WHERE proposal_id IN
             (SELECT id FROM proposals WHERE state NOT IN ('draft', 'open'))",
        [],
    ))
    .await?;
    let changed = Changed::find_by_statement(statement(
        "SELECT q.id AS proposal_id, p.path, r.head_commit_id AS head
         FROM proposals q
         JOIN work_items w ON w.id = q.work_item_id
         JOIN projects p ON p.id = w.project_id
         JOIN proposal_revisions r ON r.proposal_id = q.id AND r.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
         LEFT JOIN proposal_lock_pins i ON i.proposal_id = q.id
         WHERE q.state IN ('draft', 'open') AND i.head_commit_id IS NOT r.head_commit_id",
        [],
    ))
    .all(db)
    .await?;
    for Changed {
        proposal_id,
        path,
        head,
    } in changed
    {
        let Some(path) = ProjectPath::parse(&path) else {
            continue;
        };
        let lock = match read_lock(state, &path, &head).await {
            Ok(lock) => lock,
            Err(err) if err.status.is_server_error() => {
                tracing::warn!(project = %path, "can't read the flake.lock of a proposal: {err}");
                continue;
            }
            // It is no lock file, so it pins nothing.
            Err(_) => None,
        };
        let inputs = match lock {
            Some(lock) => inputs_of(state, lock).await?.unwrap_or_default().inputs,
            None => Vec::new(),
        };
        let projects: HashSet<String> =
            inputs.into_iter().map(|input| input.project_path).collect();
        db.execute_raw(statement(
            "INSERT INTO proposal_lock_pins (proposal_id, head_commit_id, projects)
             SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM proposals WHERE id = ?1)
             ON CONFLICT (proposal_id) DO UPDATE
             SET head_commit_id = excluded.head_commit_id, projects = excluded.projects",
            [
                proposal_id.as_str().into(),
                head.into(),
                serde_json::json!(projects).to_string().into(),
            ],
        ))
        .await?;
    }
    Ok(())
}

/// `dependents` with each after those whose projects it pins, too.
fn lowest_first(mut dependents: Vec<Dependent>) -> Vec<Dependent> {
    let pins: HashMap<ProposalId, HashSet<String>> = (dependents.iter())
        .map(|it| {
            let projects = serde_json::from_str(&it.projects).unwrap_or_default();
            (it.proposal_id.clone(), projects)
        })
        .collect();
    let mut ordered = Vec::with_capacity(dependents.len());
    while !dependents.is_empty() {
        let left: HashSet<String> = dependents.iter().map(|it| it.path.clone()).collect();
        let ready: Vec<bool> = (dependents.iter())
            .map(|it| {
                let mut pinned = pins[&it.proposal_id].iter();
                pinned.all(|path| *path == it.path || !left.contains(path))
            })
            .collect();
        // Projects that pin each other have no order.
        let any = ready.contains(&true);
        let mut ready = ready.into_iter().map(|ready| ready || !any);
        let (next, later): (Vec<_>, Vec<_>) =
            (dependents.into_iter()).partition(|_| ready.next().unwrap_or(true));
        ordered.extend(next);
        dependents = later;
    }
    ordered
}

/// Updates the pins of the proposal `merged` in every open proposal that has some. Returns whether
/// all of them are done, or can't be done at all; the others are worth another try.
async fn update_dependents(state: &AppState, merged: &ProposalId) -> ApiResult<bool> {
    let db = &state.db;
    let Some(merged) = Merged::load(state, merged).await? else {
        return Ok(true);
    };
    index_open_proposals(state).await?;
    let dependents = Dependent::find_by_statement(statement(
        "SELECT q.id AS proposal_id, p.id AS project_id, p.path, i.projects
         FROM proposal_lock_pins i JOIN proposals q ON q.id = i.proposal_id
         JOIN work_items w ON w.id = q.work_item_id JOIN projects p ON p.id = w.project_id
         WHERE q.state IN ('draft', 'open') AND p.id <> ?1 AND NOT p.pin_updates_manual_only
         AND EXISTS (SELECT 1 FROM json_each(i.projects) WHERE value = ?2)
         ORDER BY p.path, w.scoped_id",
        [
            merged.target.row.id.as_str().into(),
            merged.target.row.path.as_str().into(),
        ],
    ))
    .all(db)
    .await?;
    let mut done = true;
    for dependent in lowest_first(dependents) {
        match merged.update(state, &dependent).await {
            Ok(None) => {}
            Ok(Some(commit)) => {
                tracing::info!(
                    project = dependent.path,
                    commit,
                    "updated the pin of a merged proposal"
                );
            }
            // Someone pushed meanwhile, or the server has a problem.
            Err(err) if err.status.is_server_error() || err.code == "stale_state" => {
                tracing::warn!(
                    project = dependent.path,
                    "updating the pin of a merged proposal failed: {err}"
                );
                done = false;
            }
            Err(err) => {
                tracing::warn!(
                    project = dependent.path,
                    "can't update the pin of a merged proposal: {err}"
                );
            }
        }
    }
    Ok(done)
}

/// A proposal that merged, at least in part.
struct Merged {
    target: Target,
    number: i32,
    to_bookmark: String,
    /// The commit with which each change landed.
    landed: HashMap<String, String>,
    /// Once all of it merged: the heads that it had, and where the last group landed.
    whole: Option<(HashSet<String>, String)>,
}

impl Merged {
    async fn load(state: &AppState, id: &ProposalId) -> ApiResult<Option<Self>> {
        #[derive(FromQueryResult)]
        struct Found {
            project_id: ProjectId,
            number: i32,
            to_bookmark: String,
            state: ProposalState,
        }
        let db = &state.db;
        let found = Found::find_by_statement(statement(
            "SELECT w.project_id, w.scoped_id AS number, q.to_bookmark, q.state
             FROM proposals q JOIN work_items w ON w.id = q.work_item_id WHERE q.id = ?",
            [id.as_str().into()],
        ))
        .one(db)
        .await?;
        let Some(found) = found else {
            return Ok(None);
        };
        let row = project::Entity::find_by_id(found.project_id)
            .one(db)
            .await?;
        let target = match row {
            Some(row) => Target::load(state, row).await?,
            None => None,
        };
        let Some(target) = target else {
            return Ok(None);
        };
        let mut groups = proposal_merge_group::Entity::find()
            .filter(proposal_merge_group::Column::ProposalId.eq(id.clone()))
            .filter(proposal_merge_group::Column::State.eq(ProposalGroupState::Merged))
            .all(db)
            .await?;
        groups.sort_by_key(|group| group.merge_order);
        let mut landed = HashMap::new();
        let mut last = None;
        for group in groups {
            let Some(head) = group.merged_head_commit_id else {
                continue;
            };
            let changes = group.merged_change_ids.unwrap_or_default();
            let changes: Vec<String> = serde_json::from_value(changes).unwrap_or_default();
            landed.extend(changes.into_iter().map(|change| (change, head.clone())));
            last = Some(head);
        }
        let whole = match last.filter(|_| found.state == ProposalState::Merged) {
            Some(last) => {
                let revisions = rows::revisions(db, id).await?;
                let heads = revisions
                    .into_iter()
                    .map(|revision| revision.head_commit_id);
                Some((heads.collect(), last))
            }
            None => None,
        };
        Ok(Some(Self {
            target,
            number: found.number,
            to_bookmark: found.to_bookmark,
            landed,
            whole,
        }))
    }

    /// The commit that a pin of `rev` moves to; `None` if it stays.
    async fn newer(&self, rev: &str) -> ApiResult<Option<CommitId>> {
        let id = rows::commit_id(rev)?;
        let snapshot = &self.target.snapshot;
        let change = match snapshot.commit(&id).await {
            Ok(commit) => Some(commit.change_id.reverse_hex()),
            Err(err) if err.status.is_server_error() => return Err(err),
            Err(_) => None,
        };
        // An earlier revision may have had other changes than the ones that landed.
        let landed = change
            .as_ref()
            .and_then(|change| self.landed.get(change))
            .or_else(|| {
                let (heads, last) = self.whole.as_ref()?;
                heads.contains(rev).then_some(last)
            });
        let Some(landed) = landed.filter(|landed| !landed.eq_ignore_ascii_case(rev)) else {
            return Ok(None);
        };
        let landed = rows::commit_id(landed)?;
        // It is on trunk already, or newer than what landed.
        if change.is_some()
            && (snapshot.is_in_trunk_or_tag(&id).await?
                || snapshot.is_ancestor(&landed, &id).await?)
        {
            return Ok(None);
        }
        Ok(Some(landed))
    }

    /// Updates the pins of one proposal, and gives the commit that does it.
    async fn update(&self, state: &AppState, dependent: &Dependent) -> ApiResult<Option<String>> {
        let db = &state.db;
        let Some(path) = ProjectPath::parse(&dependent.path) else {
            return Ok(None);
        };
        let consumer = project::Entity::find_by_id(dependent.project_id.clone())
            .one(db)
            .await?;
        let Some(consumer) = consumer else {
            return Ok(None);
        };
        let active = rows::active(db, &consumer.id).await?;
        let row = active
            .iter()
            .find(|row| row.proposal.id == dependent.proposal_id);
        let Some(row) = row else {
            return Ok(None);
        };
        if !projects::merge_rules(db, &consumer).await?.web_commits()
            || !ci_shelter_pins::consumer_allowed_private_target(
                state,
                &consumer.id,
                &self.target.row,
            )
            .await?
        {
            return Ok(None);
        }
        let Some(revision) = rows::latest_revision(db, &row.proposal.id).await? else {
            return Ok(None);
        };
        let pins = async |commit: &str| {
            let Some(lock) = read_lock(state, &path, commit).await? else {
                return Ok(Vec::new());
            };
            let found = inputs_of(state, lock).await?.unwrap_or_default().inputs;
            Ok::<_, ApiError>(found)
        };
        let mut updates = Vec::new();
        let mut inherited: Option<HashSet<(Vec<String>, String)>> = None;
        for input in pins(&revision.head_commit_id).await? {
            if input.project_path != self.target.row.path || input.fixed || input.inherited {
                continue;
            }
            let Some(commit) = self.newer(&input.rev).await? else {
                continue;
            };
            // What the target of the proposal pins moves there.
            let inherited = match &mut inherited {
                Some(inherited) => inherited,
                none => none.insert(
                    (pins(&revision.base_commit_id).await?.into_iter())
                        .map(|input| (input.path, input.rev))
                        .collect(),
                ),
            };
            let pin = (input.path, input.rev);
            if inherited.contains(&pin) || updates.len() == MAX_UPDATES {
                continue;
            }
            updates.push(PinUpdate {
                path: pin.0,
                commit,
                landed: Some(self.to_bookmark.clone()),
            });
        }
        if updates.is_empty() || self.is_guarded(state, &path, &active, row).await? {
            return Ok(None);
        }
        let consumer = Consumer {
            row: &consumer,
            path: &path,
            proposal: row,
        };
        let number = Some(i64::from(self.number));
        // The author would have made the update, and may push to the proposal.
        let author = &row.proposal.author_id;
        let written = consumer.write(state, author, &self.target.row, &updates, number);
        match written.await {
            Ok(commit) => Ok(Some(commit)),
            Err(err) if err.code == "no_changes" => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Whether the source of `row` is a bookmark that moves only with a review: a protected one, or
    /// the target of another of the `active` proposals of its project.
    async fn is_guarded(
        &self,
        state: &AppState,
        path: &ProjectPath,
        active: &[rows::Row],
        row: &rows::Row,
    ) -> ApiResult<bool> {
        let proposal = &row.proposal;
        if proposal.source_kind != ProposalSourceKind::Bookmark {
            return Ok(false);
        }
        if (active.iter()).any(|other| other.proposal.to_bookmark == proposal.source_ref) {
            return Ok(true);
        }
        let target = service::target(state, path).await?;
        Ok(merge::protected_source(&target, proposal).await?.is_some())
    }
}

// ---------- Merging a set ----------

/// A proposal that merges before another one of its set, or just did.
pub(super) struct Earlier {
    pub id: ProposalId,
    pub path: String,
    pub number: i32,
    /// Merging it lands its commits as they are.
    pub keeps_commits: bool,
}

/// The first of `earlier` that proposal `#number` of `path` pins at a commit which isn't the one
/// that lands, so that it needs an update of the pin before it can merge.
pub(super) async fn pins_unmerged(
    state: &AppState,
    path: &ProjectPath,
    number: i32,
    earlier: &[Earlier],
) -> ApiResult<Option<(String, i32)>> {
    if earlier.is_empty() {
        return Ok(None);
    }
    let row = service::find_row(state, path, number).await?;
    let Some(head) = latest_proposal_head(&state.db, &row.proposal.id).await? else {
        return Ok(None);
    };
    let Some(lock) = read_lock(state, path, &head).await? else {
        return Ok(None);
    };
    let inputs = inputs_of(state, lock).await?.unwrap_or_default().inputs;
    let mut targets: HashMap<&str, Option<Target>> = HashMap::new();
    for input in &inputs {
        let pinned = &*input.project_path;
        if input.inherited || !earlier.iter().any(|earlier| earlier.path == pinned) {
            continue;
        }
        if !targets.contains_key(pinned) {
            let target = match projects::find_by_path(&state.db, pinned).await? {
                Some(row) => Target::load(state, row).await?,
                None => None,
            };
            targets.insert(pinned, target);
        }
        let Some(Some(target)) = targets.get(pinned) else {
            continue;
        };
        let Location::Proposal(found) = locate(&state.db, target, &input.rev).await? else {
            continue;
        };
        let Some(earlier) = earlier
            .iter()
            .find(|earlier| earlier.id == found.proposal_id)
        else {
            continue;
        };
        let lands = match found.status {
            ProposalPinStatus::Branch => true,
            ProposalPinStatus::OpenHead => earlier.keeps_commits,
            _ => false,
        };
        if !lands {
            return Ok(Some((earlier.path.clone(), earlier.number)));
        }
    }
    Ok(None)
}

#[treat::rpc(browser)]
pub async fn proposal_pins(
    state: &AppState,
    viewer: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<ProposalPinsView> {
    let (path, permit) = visitors::page_read(state, &viewer, &path).await?;
    visitors::within(&permit, list_pins(state, viewer.user(), &path, number)).await
}

#[treat::rpc(browser)]
pub async fn update_proposal_pin(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i32,
    input: String,
) -> ApiResult<UpdateProposalPinResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    update_pin(state, viewer.user(), &project_path, number, &input).await
}
