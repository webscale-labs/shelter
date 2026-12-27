//! Cross-repo Nix ecosystem graph, one-click `follows` cleanup proposals, and downstream dry-run
//! checks (`agent-docs/nix-forge-ux-plan.md` §8.1).
//!
//! - `shelter_input_dependents` has the inputs hosted here that each project's trunk pins, in
//!   `flake.lock` and `.tack/pins.lock.json`. [`follow_trunk`] rewrites a project's rows whenever its
//!   trunk is at another commit than the one they are of (`shelter_lock_index`), after each operation
//!   and, for all projects, at startup ([`spawn_backfill`]).
//! - [`project_dependents`] lists downstream Shelter projects pinning a project, strictly filtered
//!   through per-project read ACLs (`access::readable_sql`) so private dependents are never
//!   disclosed.
//! - [`open_follows_cleanup_proposal`] lets duplicated transitive inputs follow the flake's own, in
//!   `flake.nix` and `flake.lock` at once: Nix drops what only one of them says.
//! - [`run_downstream_dry_run`] rewrites a downstream Shelter project's lockfile to point at a
//!   specific commit of this project and queues an ephemeral scratch check on the downstream repo.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use anyhow::ensure;
use bytes::Bytes;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{
    ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult,
    TransactionTrait as _,
};
use serde_json::{Map, Value as JsonValue};
use sha2::{Digest as _, Sha256};
use shelter_proto::pb;
use shelter_proto::pins::{
    flake_lock_shelter_inputs, match_shelter_git_url, tack_lock_shelter_inputs, valid_rev,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_scratch::{self, CreateScratchRunRequest};
use crate::server::ci_shelter_pins;
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_edit::{self, Follow};
use crate::server::flake_lock::{self, LockTree, Reference, TreeInput};
use crate::server::lock_update::{self, ShelterCommit};
use crate::server::parse_worker::Worker;
use crate::server::projects;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::repo::snapshot::Snapshot;
use crate::server::server_commit::{self, NewCommit};
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};
use crate::server::visitors;

const TACK_LOCK: &str = ".tack/pins.lock.json";

const MAX_COUNTED_BEHIND: usize = 200;

/// Most dependents that one page shows.
const MAX_DEPENDENTS: usize = 100;

/// How long a page counts by how many commits the dependents are behind.
const COUNT_TIME: Duration = Duration::from_secs(3);

/// Most inputs that one cleanup lets follow another.
const MAX_FOLLOWS: usize = 64;

/// One downstream Shelter project pinning the viewed project in its trunk lockfile.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependentProjectView {
    pub project_path: String,
    pub input_name: String,
    pub pinned_commit_id: String,
    /// Commits on the dependency's trunk since `pinned_commit_id` (`None` if unrelated/unknown).
    pub commits_behind: Option<i64>,
    pub behind_more: bool,
    pub up_to_date: bool,
    /// Whether the current viewer may launch a downstream scratch dry-run on this dependent.
    pub can_dry_run: bool,
}

/// Reverse-dependency ("Used by") summary for a Shelter project's Flake page.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDependentsView {
    pub trunk_commit: Option<String>,
    pub dependents: Vec<DependentProjectView>,
    /// There are more of them than `dependents` has.
    pub more: bool,
}

/// Outcome of opening a one-click `follows` cleanup proposal.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FollowsCleanupResult {
    pub proposal_number: i32,
    pub deduplicated_edges: i32,
    pub removed_nodes: i32,
    pub summary: String,
}

/// Outcome of launching a downstream dry-run scratch check against a dependency commit.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownstreamDryRunResult {
    pub dependent_path: String,
    pub scratch_run_id: i64,
    pub commit_id: String,
    pub dependency_commit_id: String,
}

/// Creates the tables of the dependents index if they do not already exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_input_dependents (
             dependency_project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             dependent_project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             input_name TEXT NOT NULL,
             pinned_commit_id TEXT NOT NULL,
             updated_at INTEGER NOT NULL,
             PRIMARY KEY (dependency_project_id, dependent_project_id, input_name)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS idx_shelter_input_dependents_dependent
         ON shelter_input_dependents (dependent_project_id)",
        [],
    ))
    .await?;
    // The trunk commit whose lock files the rows of a dependent are of.
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_lock_index (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    Ok(())
}

// ---------- The dependents index ----------

/// The commit of the default bookmark `trunk` in `view`; `None` without one, or in a conflict.
fn trunk_commit(view: &pb::View, trunk: &str) -> Option<String> {
    let target = rows::view_target(view, pb::RefKind::Bookmark, trunk)?;
    Some(hex::encode(target.as_normal()?))
}

/// Brings the dependents index up to date with the trunk of the project `project_id` in `view`, whose
/// default bookmark is `trunk`. That is cheap when the trunk didn't move.
pub(crate) async fn follow_trunk(
    state: &AppState,
    project_id: &ProjectId,
    view: &pb::View,
    trunk: &str,
) -> anyhow::Result<()> {
    let commit = trunk_commit(view, trunk).unwrap_or_default();
    let sql = "SELECT commit_id FROM shelter_lock_index WHERE project_id = ?";
    let indexed = state
        .db
        .query_one_raw(statement(sql, [project_id.as_str().into()]))
        .await?;
    let indexed: Option<String> = indexed.map(|row| row.try_get_by_index(0)).transpose()?;
    if indexed.as_ref() != Some(&commit) {
        index_project_dependents(state, project_id, &commit).await?;
    }
    Ok(())
}

/// Indexes, in the background, the projects whose trunk moved while nothing indexed it: all of them
/// after an upgrade from a version without the index.
pub fn spawn_backfill(state: AppState) {
    let background = state.background.clone();
    background.clone().spawn(async move {
        if let Some(Err(err)) = background.until_stop(backfill(&state)).await {
            tracing::warn!("cannot index the dependents of flakes: {err:#}");
        }
    });
}

async fn backfill(state: &AppState) -> anyhow::Result<()> {
    for row in project::Entity::find().all(&state.db).await? {
        // The stored view, without loading the project.
        let id = StorageProjectId::new(*row.id.uuid().as_bytes());
        let indexed = async {
            let stored = state.registry.storage().latest_op(id).await?;
            let view = stored.and_then(|op| op.view).unwrap_or_default();
            follow_trunk(state, &row.id, &view, &row.default_bookmark).await
        };
        if let Err(err) = indexed.await {
            tracing::warn!(project = row.path, "cannot index flake dependents: {err:#}");
        }
    }
    Ok(())
}

/// Replaces the rows of the project `dependent` with the inputs in the lock files of its commit
/// `commit`, which is empty for a project without a trunk. Returns how many there are.
async fn index_project_dependents(
    state: &AppState,
    dependent: &ProjectId,
    commit: &str,
) -> anyhow::Result<usize> {
    // The pinned commit of each input, by the paths of the projects and the inputs.
    let mut pins: BTreeMap<(String, String), String> = BTreeMap::new();
    if !commit.is_empty() {
        let commit = rows::commit_id(commit)?;
        let id = StorageProjectId::new(*dependent.uuid().as_bytes());
        let snapshot = state.registry.snapshot_by_id(id).await?;
        // A file that is no lock file pins nothing.
        let flake = flake_lock::read_text(&snapshot, &commit, "flake.lock")
            .await
            .ok()
            .flatten();
        let tack = flake_lock::read_text(&snapshot, &commit, TACK_LOCK)
            .await
            .ok()
            .flatten();
        let origin = state.auth_runtime.origin.clone();
        let found = tokio::task::spawn_blocking(move || {
            let flake = flake.and_then(|text| flake_lock_shelter_inputs(&text, &origin).ok());
            let tack = tack.and_then(|text| tack_lock_shelter_inputs(&text, &origin).ok());
            [flake, tack]
                .into_iter()
                .flatten()
                .flat_map(|found| found.inputs)
                .collect::<Vec<_>>()
        })
        .await?;
        for input in found {
            pins.entry((input.project_path, input.path.join("/")))
                .or_insert(input.rev);
        }
    }

    let now = now_millis();
    let txn = state.db.begin().await?;
    txn.execute_raw(statement(
        "DELETE FROM shelter_input_dependents WHERE dependent_project_id = ?",
        [dependent.as_str().into()],
    ))
    .await?;
    let mut indexed = 0;
    for ((path, input), rev) in pins {
        let inserted = txn
            .execute_raw(statement(
                "INSERT INTO shelter_input_dependents
                     (dependency_project_id, dependent_project_id, input_name, pinned_commit_id,
                      updated_at)
                 SELECT id, ?2, ?3, ?4, ?5 FROM projects WHERE path = ?1 AND id <> ?2",
                [
                    path.into(),
                    dependent.as_str().into(),
                    input.into(),
                    rev.into(),
                    now.into(),
                ],
            ))
            .await?;
        indexed += inserted.rows_affected() as usize;
    }
    txn.execute_raw(statement(
        "INSERT INTO shelter_lock_index (project_id, commit_id) VALUES (?, ?)
         ON CONFLICT (project_id) DO UPDATE SET commit_id = excluded.commit_id",
        [dependent.as_str().into(), commit.into()],
    ))
    .await?;
    txn.commit().await?;
    Ok(indexed)
}

/// Lists Shelter projects that depend on `path` via their trunk lockfile, filtered by the viewer's
/// read permissions so private dependents are never disclosed.
#[treat::rpc(browser)]
pub async fn project_dependents(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
) -> ApiResult<ProjectDependentsView> {
    let (project_path, _permit) = visitors::page_read(state, &visitor, &path).await?;
    let Some(dependency) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    project_dependents_inner(state, visitor.id(), &project_path, &dependency).await
}

pub(crate) async fn project_dependents_inner(
    state: &AppState,
    viewer: Option<&UserId>,
    path: &ProjectPath,
    dependency: &project::Model,
) -> ApiResult<ProjectDependentsView> {
    #[derive(FromQueryResult)]
    struct Pin {
        project_id: ProjectId,
        project_path: String,
        input_name: String,
        pinned_commit_id: String,
    }
    let mut pins = Pin::find_by_statement(statement(
        format!(
            "SELECT p.id AS project_id, p.path AS project_path, d.input_name, d.pinned_commit_id
             FROM shelter_input_dependents d JOIN projects p ON p.id = d.dependent_project_id
             WHERE d.dependency_project_id = ?1 AND {}
             ORDER BY p.path, d.input_name LIMIT ?3",
            access::readable_sql("p", "?2")
        ),
        [
            dependency.id.as_str().into(),
            viewer.map(|viewer| viewer.as_str().to_owned()).into(),
            (MAX_DEPENDENTS as i64 + 1).into(),
        ],
    ))
    .all(&state.db)
    .await?;
    let more = pins.len() > MAX_DEPENDENTS;
    pins.truncate(MAX_DEPENDENTS);

    let snapshot = state.registry.snapshot(path).await?;
    // A project without a commit has no trunk.
    let trunk = snapshot
        .resolve("trunk()")
        .await
        .ok()
        .map(|commit| commit.hex());
    let start = Instant::now();
    let mut counted: HashMap<String, Option<(usize, bool)>> = HashMap::new();
    let mut dependents = Vec::with_capacity(pins.len());
    for pin in pins {
        let rev = pin.pinned_commit_id;
        let up_to_date = trunk.as_ref() == Some(&rev);
        let behind = if up_to_date {
            Some((0, false))
        } else if let Some(behind) = counted.get(&rev) {
            *behind
        } else if let Some(trunk) = trunk.as_ref().filter(|_| start.elapsed() < COUNT_TIME)
            && valid_rev(&rev)
        {
            // The commit may be gone: then the range would be all of trunk.
            let behind = match snapshot.resolve(&format!("commit_id({rev})")).await {
                Ok(_) => {
                    let revset = format!("commit_id({rev})..commit_id({trunk})");
                    snapshot.count(&revset, MAX_COUNTED_BEHIND).await.ok()
                }
                Err(_) => None,
            };
            counted.insert(rev.clone(), behind);
            behind
        } else {
            None
        };
        let can_dry_run = viewer.is_some()
            && ci_shelter_pins::consumer_allowed_private_target(state, &pin.project_id, dependency)
                .await?;
        dependents.push(DependentProjectView {
            project_path: pin.project_path,
            input_name: pin.input_name,
            pinned_commit_id: rev,
            commits_behind: behind.map(|(count, _)| count as i64),
            behind_more: behind.is_some_and(|(_, more)| more),
            up_to_date,
            can_dry_run,
        });
    }
    Ok(ProjectDependentsView {
        trunk_commit: trunk,
        dependents,
        more,
    })
}

// ---------- Letting inputs follow others ----------

/// What an input is, whatever its commit: two inputs with the same one can be one. It mirrors
/// `src/lib/flake.ts`.
fn input_identity(input: &TreeInput<'_>) -> Option<String> {
    let text = |name: &str| input.locked.get(name).and_then(JsonValue::as_str);
    let kind = text("type")?;
    let source = match kind {
        "github" | "gitlab" | "sourcehut" => format!(
            "{}/{}/{}",
            text("host").unwrap_or_default(),
            text("owner")?.to_ascii_lowercase(),
            text("repo")?.to_ascii_lowercase()
        ),
        _ => {
            // The locked URL of a channel's or a forge's tarball is another one for each revision.
            let asked = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
            let asked = asked("url").filter(|_| kind == "tarball" && asked("type") == Some(kind));
            let url = asked.or_else(|| text("url"))?;
            url.split('?').next().unwrap_or(url).to_owned()
        }
    };
    let dir = text("dir").unwrap_or_default();
    Some(format!("{kind}:{source}?dir={dir}&flake={}", input.flake))
}

/// One of the flake's own inputs, which copies of it can follow.
struct Own {
    name: String,
    branch: Option<String>,
}

/// The branch, tag, or commit that whoever declared `input` asked for; `None` for the default one.
fn asked_branch(input: &TreeInput<'_>) -> Option<String> {
    let text = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
    let name = text("rev").or_else(|| text("ref"))?;
    Some(name.strip_prefix("refs/heads/").unwrap_or(name).to_owned())
}

/// Which of `own`, which are all of the repository of `input`, `input` can follow: one of the same
/// branch. An input that asks for no branch can follow the only one of another. It mirrors
/// `src/lib/flake.ts`.
fn follow_target<'a>(own: &'a [Own], input: &TreeInput<'_>) -> Option<&'a str> {
    let branch = asked_branch(input);
    let named = |own: &&Own| input.path.last() == Some(&own.name);
    let same = || own.iter().filter(|own| own.branch == branch);
    let found = same().find(named).or_else(|| same().next());
    let found = found.or_else(|| match own {
        _ if branch.is_some() => None,
        [only] => Some(only),
        several => several.iter().find(named),
    });
    found.map(|own| own.name.as_str())
}

/// `flake.nix` and `flake.lock` with fewer copies of the same input.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct FollowsCleanup {
    nix: String,
    lock: String,
    follows: Vec<Follow>,
    removed: usize,
}

/// Lets each nested input that is one of the flake's own inputs, too, follow that; `None` if there
/// is none. It leaves out those of another branch ([`follow_target`]), those that `flake.nix` gives another URL on purpose, and those that would
/// make two inputs need each other. A hostile `flake.nix` can crash the parser, so the server calls
/// this through [`Worker::clean_follows`].
pub(crate) fn clean_follows(nix: &str, lock: &str) -> anyhow::Result<Option<FollowsCleanup>> {
    let mut tree = LockTree::parse(lock)?;
    let declared = flake_lock::declarations(nix)
        .map_err(|err| err.context("the inputs in flake.nix can't be read"))?;
    let before = tree.count();
    let mut own: BTreeMap<String, Vec<Own>> = BTreeMap::new();
    for name in tree.roots().filter(|name| flake_edit::valid_name(name)) {
        let input = tree.input(std::slice::from_ref(name))?;
        if let Some(identity) = input_identity(&input) {
            own.entry(identity).or_default().push(Own {
                name: name.clone(),
                branch: asked_branch(&input),
            });
        }
    }
    // Which of the flake's own inputs follow which others somewhere below.
    let mut needs = tree.needs();
    let reaches = |needs: &BTreeMap<String, BTreeSet<String>>, from: &str, to: &str| {
        let (mut left, mut seen) = (vec![from.to_owned()], Vec::new());
        while let Some(at) = left.pop() {
            if at == to {
                return true;
            }
            if !seen.contains(&at) {
                left.extend(needs.get(&at).into_iter().flatten().cloned());
                seen.push(at);
            }
        }
        false
    };
    let mut follows = Vec::new();
    let duplicates = tree.inputs(MAX_FOLLOWS, |input| {
        let [top, _, ..] = &input.path[..] else {
            return false;
        };
        let copied = input_identity(input).and_then(|identity| own.get(&identity));
        let Some(target) = copied.and_then(|own| follow_target(own, input)) else {
            return false;
        };
        let mut above = Some(&declared);
        let mut replaced = false;
        for name in &input.path {
            let found = above.and_then(|inputs| inputs.get(name));
            above = found.map(|input| &input.inputs);
            replaced = found.is_some_and(|input| input.reference != None::<Reference>);
        }
        if replaced
            || !input.path.iter().all(|name| flake_edit::valid_name(name))
            || reaches(&needs, target, top)
        {
            return false;
        }
        let needed = needs.entry(top.clone()).or_default();
        needed.insert(target.to_owned());
        follows.push(Follow {
            path: input.path.clone(),
            target: target.to_owned(),
        });
        true
    });
    drop(duplicates);
    if follows.is_empty() {
        return Ok(None);
    }
    for Follow { path, target } in &follows {
        tree.follow(path, vec![target.clone()])?;
    }
    Ok(Some(FollowsCleanup {
        nix: flake_edit::add_follows(nix, &follows)?,
        lock: tree.text()?,
        removed: before - tree.count(),
        follows,
    }))
}

/// Opens a server-signed proposal deduplicating redundant transitive inputs in `flake.lock` into
/// `follows` edges targeting the flake's root inputs, which `flake.nix` declares, too.
#[treat::rpc(browser)]
pub async fn open_follows_cleanup_proposal(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<FollowsCleanupResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    open_follows_cleanup(state, &viewer.user().id, &project_path).await
}

async fn open_follows_cleanup(
    state: &AppState,
    user: &UserId,
    path: &ProjectPath,
) -> ApiResult<FollowsCleanupResult> {
    let Some(project_row) = projects::find_by_path(&state.db, path.as_str()).await? else {
        return Err(ApiError::project_not_found(path));
    };
    if !projects::merge_rules(&state.db, &project_row)
        .await?
        .web_commits()
    {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "{path} requires personal SSH signatures on every change, so Shelter cannot open \
                 server-signed follows cleanup proposals."
            ),
        ));
    }
    let snapshot = state.registry.snapshot(path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let read = async |name: &str| {
        let text = read_file(&snapshot, &trunk, name).await?;
        text.ok_or_else(|| {
            ApiError::bad_request(
                "missing_lockfile",
                format!("This repository has no {name} on trunk."),
            )
        })
    };
    let (nix, lock) = (read("flake.nix").await?, read("flake.lock").await?);
    let mut worker = Worker::new(snapshot.project().id, Some(user));
    let cleanup = worker
        .clean_follows(&nix, &lock)
        .await?
        .map_err(|err| ApiError::bad_request("dedup_failed", err))?;
    drop(worker);
    let Some(cleanup) = cleanup else {
        return Err(ApiError::conflict(
            "no_duplicates",
            "No nested input of flake.lock is a copy of one of the flake's own inputs.",
        ));
    };

    let (edges, removed) = (cleanup.follows.len(), cleanup.removed);
    let plural = if edges == 1 { "" } else { "s" };
    let mut message = format!(
        "flake: let {edges} nested input{plural} follow the flake's own\n\n\
         This removes {removed} locked inputs. flake.nix now has:\n\n```nix\n"
    );
    for follow in &cleanup.follows {
        message.push_str(&format!("{follow}\n"));
    }
    message.push_str("```\n");

    let digest = Sha256::digest([cleanup.nix.as_bytes(), cleanup.lock.as_bytes()].concat());
    let key = format!(
        "follows-cleanup:{}:{}",
        trunk.hex(),
        hex::encode(&digest[..8])
    );
    let file = |name: &str| RepoPathBuf::from_internal_string(name).map_err(ApiError::internal);
    let edit = FileEdit {
        file: file("flake.nix")?,
        base: trunk,
        contents: cleanup.nix,
        more: vec![(file("flake.lock")?, cleanup.lock)],
        message,
        key,
        updater: false,
    };
    let to = SaveTo::NewProposal(project_row.default_bookmark.clone());
    let saved = file_edit::save(state, user, path, edit, to).await?;
    lock_update::record_proposal(&state.db, &project_row.id, &saved).await?;
    let proposal_number = saved
        .proposal
        .ok_or_else(|| ApiError::internal("proposal number missing after save"))?;
    Ok(FollowsCleanupResult {
        proposal_number,
        deduplicated_edges: edges as i32,
        removed_nodes: removed as i32,
        summary: format!(
            "Opened proposal #{proposal_number}, which lets {edges} nested input{plural} follow the \
             flake's own and removes {removed} locked inputs."
        ),
    })
}

/// The text file `name` of `commit`; `None` if there is none.
async fn read_file(
    snapshot: &Snapshot,
    commit: &CommitId,
    name: &str,
) -> ApiResult<Option<String>> {
    let text = flake_lock::read_text(snapshot, commit, name).await;
    text.map_err(|err| ApiError::bad_request("unreadable_file", format!("{err:#}")))
}

// ---------- Checking a commit in the projects that use it ----------

/// The Tack lock file in `text` with each entry of the project `dependency` at `commit`; `None` if it
/// has none.
fn repin_tack(
    text: &str,
    origin: &str,
    dependency: &str,
    commit: &ShelterCommit<'_>,
) -> anyhow::Result<Option<String>> {
    let mut json: JsonValue = serde_json::from_str(text)?;
    let mut found = false;
    let entries = json.as_object_mut().into_iter().flat_map(Map::values_mut);
    for pin in entries.filter_map(JsonValue::as_object_mut) {
        let text = |name: &str| pin.get(name).and_then(JsonValue::as_str);
        let url = text("url").filter(|_| text("type") == Some("git"));
        if url
            .and_then(|url| match_shelter_git_url(url, origin))
            .as_deref()
            == Some(dependency)
        {
            lock_update::set_tack_pin(pin, &commit.meta)?;
            found = true;
        }
    }
    Ok(if found {
        Some(flake_lock::pretty(&json)?)
    } else {
        None
    })
}

/// The `flake.lock` in `text`, beside the `flake.nix` in `nix`, with each input of the project
/// `dependency` at `commit`; `None` if it has none.
async fn repin_flake(
    state: &AppState,
    nix: Option<&str>,
    text: &str,
    dependency: &str,
    commit: &ShelterCommit<'_>,
) -> anyhow::Result<Option<String>> {
    let origin = &state.auth_runtime.origin;
    let lock = text.to_owned();
    let mut tree = flake_lock::background(move || LockTree::parse(&lock)).await?;
    let pins = tree.inputs(MAX_FOLLOWS + 1, |input| {
        let text = |name: &str| input.locked.get(name).and_then(JsonValue::as_str);
        let url = text("url").filter(|_| text("type") == Some("git"));
        url.and_then(|url| match_shelter_git_url(url, origin))
            .as_deref()
            == Some(dependency)
    });
    let paths: Vec<_> = pins.into_iter().map(|input| input.path).collect();
    ensure!(
        paths.len() <= MAX_FOLLOWS,
        "it has too many inputs of {dependency}"
    );
    if paths.is_empty() {
        return Ok(None);
    }
    let overrides = lock_update::overrides(nix).await;
    for path in paths {
        commit
            .lock(state, &mut tree, &path, overrides.as_ref(), None)
            .await?;
    }
    Ok(Some(flake_lock::background(move || tree.text()).await?))
}

/// Launches an isolated scratch dry-run check on a downstream Shelter project with its `flake.lock`
/// and Tack lock file temporarily pointed at `dependency_rev` (default `trunk()`) of
/// `dependency_path`.
#[treat::rpc(browser)]
pub async fn run_downstream_dry_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    dependency_path: String,
    dependent_path: String,
    dependency_rev: Option<String>,
) -> ApiResult<DownstreamDryRunResult> {
    let user = viewer.user();
    let dependency = access::readable(&state.db, &user.id, &dependency_path).await?;
    let dependent = access::readable(&state.db, &user.id, &dependent_path).await?;
    if !ci_shelter_pins::consumer_allowed_private_target(state, &dependent.id, &dependency).await? {
        return Err(ApiError::forbidden(ci_shelter_pins::PRIVATE_INPUT_DENIED));
    }
    let (dependency_path, dependent_path) = (
        access::project_path(state, &user.id, &dependency.path).await?,
        access::project_path(state, &user.id, &dependent.path).await?,
    );

    let rev = dependency_rev
        .as_deref()
        .map(str::trim)
        .filter(|rev| !rev.is_empty());
    let (snapshot, commit) = repinned(
        state,
        &dependency_path,
        rev.unwrap_or("trunk()"),
        &dependent_path,
    )
    .await?;
    let RepinnedLocks {
        parent,
        files,
        dependency_commit_id,
    } = commit;

    // One change per dependency, so that a later run of it replaces this one.
    let digest = Sha256::digest(format!("dry-run:{}:{}", dependency.id, dependent.id));
    let change = &digest[..snapshot.project().format().change_id_length as usize];
    let written = server_commit::write(
        state,
        &snapshot,
        user,
        NewCommit {
            parent,
            files,
            description: format!(
                "downstream dry-run: test {dependency_path} @ {}\n",
                &dependency_commit_id[..12]
            ),
            change_id: Some(ChangeId::new(change.to_vec())),
        },
    )
    .await?;

    let commit_id = written.id.hex();
    let scratch = ci_scratch::create_scratch_run(
        state,
        user,
        &dependent_path,
        CreateScratchRunRequest {
            commit_id: commit_id.clone(),
            change_id: hex::encode(change),
            run_effects: false,
            effect: None,
            packs: written.packs,
        },
    )
    .await?;

    Ok(DownstreamDryRunResult {
        dependent_path: dependent_path.as_str().to_owned(),
        scratch_run_id: scratch.id,
        commit_id,
        dependency_commit_id,
    })
}

/// The lock files of a dependent that name another commit of a dependency.
struct RepinnedLocks {
    /// The trunk that they go on top of.
    parent: CommitId,
    files: Vec<(RepoPathBuf, Bytes)>,
    dependency_commit_id: String,
}

/// Points the lock files on the trunk of `dependent` at the commit `rev` of `dependency`. Gives them
/// with the snapshot of the dependent.
async fn repinned(
    state: &AppState,
    dependency: &ProjectPath,
    rev: &str,
    dependent: &ProjectPath,
) -> ApiResult<(Snapshot, RepinnedLocks)> {
    let source = state.registry.snapshot(dependency).await?;
    let id = source.resolve(rev).await?;
    let dependency_commit_id = id.hex();
    let commit = ShelterCommit::at(&source, id)
        .await
        .map_err(ApiError::internal)?;

    let snapshot = state.registry.snapshot(dependent).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let failed = |err: anyhow::Error| ApiError::bad_request("rewrite_failed", format!("{err:#}"));
    let mut files = Vec::new();
    let mut add = |name: &str, text: String| -> ApiResult<()> {
        let file = RepoPathBuf::from_internal_string(name).map_err(ApiError::internal)?;
        files.push((file, Bytes::from(text)));
        Ok(())
    };
    let flake = read_file(&snapshot, &trunk, "flake.lock").await?;
    let tack = read_file(&snapshot, &trunk, TACK_LOCK).await?;
    if flake.is_none() && tack.is_none() {
        return Err(ApiError::bad_request(
            "missing_lockfile",
            format!("{dependent} has neither flake.lock nor {TACK_LOCK} on trunk"),
        ));
    }
    if let Some(text) = flake {
        let nix = read_file(&snapshot, &trunk, "flake.nix").await?;
        let repinned = repin_flake(state, nix.as_deref(), &text, dependency.as_str(), &commit);
        if let Some(text) = repinned.await.map_err(failed)? {
            add("flake.lock", text)?;
        }
    }
    if let Some(text) = tack {
        let origin = &state.auth_runtime.origin;
        let repinned = repin_tack(&text, origin, dependency.as_str(), &commit);
        if let Some(text) = repinned.map_err(failed)? {
            add(TACK_LOCK, text)?;
        }
    }
    if files.is_empty() {
        return Err(ApiError::bad_request(
            "dependency_not_pinned",
            format!("{dependent} does not pin {dependency} in its lock files"),
        ));
    }
    let locks = RepinnedLocks {
        parent: trunk,
        files,
        dependency_commit_id,
    };
    Ok((snapshot, locks))
}

#[cfg(test)]
mod tests {
    use sea_orm::{ActiveModelTrait as _, IntoActiveModel as _, Set};
    use serde_json::json;

    use super::*;
    use crate::server::enums::ProjectVisibility;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};

    const NIX: &str = "{ outputs = _: { }; }\n";
    const HASH: &str = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";

    /// `copies.before.lock` is of Nix 2.34.8, and `copies.after.lock` what `nix flake lock` makes of
    /// it beside `copies.after.nix`.
    #[test]
    fn copies_of_inputs_follow_the_flakes_own_in_both_files() {
        let nix = include_str!("../tests/flake_lock/copies.before.nix");
        let lock = include_str!("../tests/flake_lock/copies.before.lock");
        let cleanup = clean_follows(nix, lock).unwrap().unwrap();
        if let Ok(dir) = std::env::var("SHELTER_WRITE_FIXTURES") {
            std::fs::write(format!("{dir}/flake.nix"), &cleanup.nix).unwrap();
            std::fs::write(format!("{dir}/flake.lock.ours"), &cleanup.lock).unwrap();
        }
        assert_eq!(
            cleanup.nix,
            include_str!("../tests/flake_lock/copies.after.nix")
        );
        assert_eq!(
            cleanup.lock,
            include_str!("../tests/flake_lock/copies.after.lock")
        );
        assert_eq!(cleanup.follows.len(), 6);
        assert_eq!(cleanup.removed, 6);
        // Nothing is left to do.
        assert!(
            clean_follows(&cleanup.nix, &cleanup.lock)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_cleanup_keeps_what_is_not_a_copy() {
        let input = |dir: &str, inputs: JsonValue| {
            let source = json!({ "type": "github", "owner": "o", "repo": "r", "dir": dir });
            json!({ "locked": source, "original": source, "inputs": inputs })
        };
        let lock = |a: JsonValue, b: JsonValue, copy: JsonValue| {
            let nodes = json!({
                "root": { "inputs": { "a": "a", "b": "b" } }, "a": a, "b": b, "copy": copy,
            });
            json!({ "version": 7, "root": "root", "nodes": nodes }).to_string()
        };
        let nix = "{ inputs.a.url = \"github:o/r?dir=a\"; inputs.b.url = \"github:o/r?dir=b\"; \
                   outputs = _: { }; }";
        let none = json!({});
        // Two flakes of one repository.
        let other = lock(
            input("a", json!({ "x": "copy" })),
            input("b", none.clone()),
            input("c", none.clone()),
        );
        assert!(clean_follows(nix, &other).unwrap().is_none());
        // `b` needs `a` already, so `a` can't follow it, and `b` can't follow itself.
        let cycle = lock(
            input("a", json!({ "x": "copy" })),
            input("b", json!({ "x": ["a"], "y": "copy" })),
            input("b", none.clone()),
        );
        assert!(clean_follows(nix, &cycle).unwrap().is_none());
        // An input that flake.nix replaces on purpose.
        let copy = lock(
            input("a", json!({ "x": "copy" })),
            input("b", none.clone()),
            input("b", none),
        );
        assert!(clean_follows(nix, &copy).unwrap().is_some());
        let forked = nix.replace(
            "outputs",
            "inputs.a.inputs.x.url = \"github:o/r?dir=b\"; outputs",
        );
        assert!(clean_follows(&forked, &copy).unwrap().is_none());
    }

    #[test]
    fn copies_follow_the_input_of_their_branch() {
        let source = |branch: Option<&str>| {
            let mut source = json!({ "type": "github", "owner": "NixOS", "repo": "nixpkgs" });
            if let Some(branch) = branch {
                source["ref"] = branch.into();
            }
            source
        };
        let node = |original: JsonValue| json!({ "locked": source(None), "original": original });
        let cleaned = |own: &[(&str, Option<&str>)], nested: &str, original: JsonValue| {
            let mut nodes = json!({ "copy": node(original) });
            let mut inputs = json!({ "tool": "tool" });
            let mut nix = "{ inputs.tool.url = \"github:o/tool\";\n".to_owned();
            nodes["tool"] = json!({
                "locked": { "type": "github", "owner": "o", "repo": "tool" },
                "original": { "type": "github", "owner": "o", "repo": "tool" },
                "inputs": { nested: "copy" },
            });
            for (name, branch) in own {
                nodes[*name] = node(source(*branch));
                inputs[*name] = (*name).into();
                let branch = branch
                    .map(|branch| format!("/{branch}"))
                    .unwrap_or_default();
                nix += &format!("inputs.{name}.url = \"github:NixOS/nixpkgs{branch}\";\n");
            }
            nix += "outputs = _: { }; }";
            nodes["root"] = json!({ "inputs": inputs });
            let lock = json!({ "version": 7, "root": "root", "nodes": nodes }).to_string();
            let cleanup = clean_follows(&nix, &lock).unwrap()?;
            Some(cleanup.follows[0].target.clone())
        };
        let (stable, unstable) = (Some("nixos-26.11"), Some("nixos-unstable"));
        let both = [("nixpkgs", stable), ("nixpkgs-unstable", unstable)];
        let target = |target: &str| Some(target.to_owned());
        assert_eq!(
            cleaned(&both, "nixpkgs", source(unstable)),
            target("nixpkgs-unstable")
        );
        assert_eq!(cleaned(&both, "nixpkgs", source(stable)), target("nixpkgs"));
        assert_eq!(cleaned(&both, "nixpkgs", source(Some("master"))), None);
        // One own input of another branch is no copy either.
        assert_eq!(cleaned(&both[..1], "nixpkgs", source(unstable)), None);
        // One that asks for no branch takes what there is, or the one of its name.
        let any = || json!({ "type": "indirect", "id": "nixpkgs" });
        assert_eq!(cleaned(&both[..1], "pkgs", any()), target("nixpkgs"));
        assert_eq!(cleaned(&both, "nixpkgs", any()), target("nixpkgs"));
        assert_eq!(cleaned(&both, "pkgs", any()), None);
        let default = [("a", stable), ("b", None)];
        assert_eq!(cleaned(&default, "a", any()), target("b"));
        // A commit that the tool's author chose.
        let mut fixed = source(None);
        fixed["rev"] = "1".repeat(40).into();
        assert_eq!(cleaned(&both, "nixpkgs", fixed), None);
    }

    async fn push(
        f: &ProjectFixture,
        path: &str,
        (seed, parent): (u8, Option<&Bytes>),
        files: &[(&str, &str)],
    ) -> Bytes {
        let mut objects = Objects::new();
        let parents: Vec<&Bytes> = parent.into_iter().collect();
        let tack: Vec<_> = (files.iter())
            .filter_map(|(name, text)| Some((name.strip_prefix(".tack/")?, text.as_bytes())))
            .collect();
        let tack = (!tack.is_empty()).then(|| objects.tree(&tack));
        let plain = files.iter().filter(|(name, _)| !name.contains('/'));
        let blobs: Vec<_> = plain
            .map(|(name, text)| {
                (
                    *name,
                    objects.raw(shelter_proto::ObjectKind::File, text.as_bytes()),
                )
            })
            .collect();
        let mut entries: Vec<(&str, &str, &[u8])> = blobs
            .iter()
            .map(|(name, id)| ("100644", *name, &id[..]))
            .collect();
        entries.extend(tack.as_ref().map(|tree| ("40000", ".tack", &tree[..])));
        let tree = objects.tree_entries(&entries);
        let commit = objects.commit(seed, &parents, &tree, "c");
        let request = crate::tests::push_request(
            objects.finish(),
            vec![update("main", parent, Some(&commit))],
        );
        let uri = format!("{}/push", crate::tests::project_uri(path));
        let body = prost::Message::encode_to_vec(&request);
        let reply =
            crate::tests::send_as(&f.app, "POST", &uri, Some(&f.alice.bearer()), body).await;
        let response: pb::PushResponse = prost::Message::decode(reply.body).unwrap();
        assert!(response.accepted, "{response:?}");
        commit
    }

    async fn net(paths: &[&'static str]) -> ProjectFixture {
        let f = ProjectFixture::new(paths[0]).await;
        for path in &paths[1..] {
            create_project(&f.app, path).await;
            crate::tests::set_owner(&f.state, path, &f.alice).await;
        }
        f
    }

    async fn row(f: &ProjectFixture, path: &str) -> project::Model {
        projects::find_by_path(&f.state.db, path)
            .await
            .unwrap()
            .unwrap()
    }

    async fn make_private(f: &ProjectFixture, path: &str) {
        let mut row = row(f, path).await.into_active_model();
        row.visibility = Set(ProjectVisibility::Private);
        row.update(&f.state.db).await.unwrap();
    }

    /// A `flake.lock` with the input `lib` at `commit` of the project at `path`.
    fn flake_lock(f: &ProjectFixture, path: &str, commit: &Bytes) -> String {
        let url = format!("{}/{path}.git", f.state.auth_runtime.origin);
        let lock = json!({
            "root": "root",
            "version": 7,
            "nodes": {
                "root": { "inputs": { "lib": "lib" } },
                "lib": {
                    "locked": { "type": "git", "url": url, "rev": hex::encode(commit), "narHash": HASH },
                    "original": { "type": "git", "url": url },
                },
            },
        });
        lock.to_string()
    }

    fn tack_lock(f: &ProjectFixture, path: &str, commit: &Bytes) -> String {
        let url = format!("{}/{path}.git", f.state.auth_runtime.origin);
        let lock = json!({
            "$declared": { "lib": format!("shelter:{path}") },
            "lib": { "type": "git", "url": url, "rev": hex::encode(commit), "narHash": HASH, "signedBy": "x" },
            "other": { "type": "github", "owner": "o", "repo": "r", "rev": "1".repeat(40) },
        });
        lock.to_string()
    }

    async fn dependents(
        f: &ProjectFixture,
        viewer: Option<&UserId>,
        path: &str,
    ) -> ProjectDependentsView {
        let dependency = row(f, path).await;
        let path = ProjectPath::parse(path).unwrap();
        project_dependents_inner(&f.state, viewer, &path, &dependency)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn pushes_and_a_start_index_the_dependents_that_viewers_may_see() {
        let f = net(&["used/lib", "used/flake", "used/tack", "used/private"]).await;
        let lib = push(&f, "used/lib", (1, None), &[("flake.nix", NIX)]).await;
        let lock = flake_lock(&f, "used/lib", &lib);
        let tack = tack_lock(&f, "used/lib", &lib);
        // No proposal and no CI, so nothing else follows these projects.
        let flake = push(&f, "used/flake", (1, None), &[("flake.lock", &lock)]).await;
        push(&f, "used/tack", (1, None), &[(TACK_LOCK, &tack)]).await;
        push(&f, "used/private", (1, None), &[("flake.lock", &lock)]).await;
        make_private(&f, "used/private").await;

        let paths = |view: &ProjectDependentsView| -> Vec<String> {
            view.dependents
                .iter()
                .map(|it| it.project_path.clone())
                .collect()
        };
        let all = dependents(&f, Some(&f.alice.id), "used/lib").await;
        assert_eq!(paths(&all), ["used/flake", "used/private", "used/tack"]);
        assert!(
            all.dependents
                .iter()
                .all(|it| it.up_to_date && it.can_dry_run && it.input_name == "lib")
        );
        let bobs = dependents(&f, Some(&f.bob.id), "used/lib").await;
        assert_eq!(paths(&bobs), ["used/flake", "used/tack"]);
        assert_eq!(
            paths(&dependents(&f, None, "used/lib").await),
            Vec::<String>::new()
        );

        push(
            &f,
            "used/lib",
            (2, Some(&lib)),
            &[("flake.nix", NIX), ("a", "")],
        )
        .await;
        push(&f, "used/flake", (2, Some(&flake)), &[("a", "")]).await;
        let after = dependents(&f, Some(&f.bob.id), "used/lib").await;
        assert_eq!(paths(&after), ["used/tack"]);
        assert_eq!(after.dependents[0].commits_behind, Some(1));

        // A server from before the index has neither table, and a row that nobody checked.
        for sql in [
            "DELETE FROM shelter_input_dependents",
            "DELETE FROM shelter_lock_index",
        ] {
            f.state.db.execute_raw(statement(sql, [])).await.unwrap();
        }
        assert!(
            dependents(&f, Some(&f.bob.id), "used/lib")
                .await
                .dependents
                .is_empty()
        );
        backfill(&f.state).await.unwrap();
        assert_eq!(
            paths(&dependents(&f, Some(&f.bob.id), "used/lib").await),
            ["used/tack"]
        );
        // A commit that doesn't exist, and text that is none.
        for pinned in ["ab".repeat(20), "a)|all()|commit_id(a".to_owned()] {
            let sql = "UPDATE shelter_input_dependents SET pinned_commit_id = ?";
            let update = statement(sql, [pinned.into()]);
            f.state.db.execute_raw(update).await.unwrap();
            let view = dependents(&f, Some(&f.bob.id), "used/lib").await;
            assert_eq!(view.dependents[0].commits_behind, None);
        }
    }

    #[tokio::test]
    async fn a_lock_file_and_a_page_have_a_limited_number_of_dependents() {
        let f = net(&["many/lib", "many/app"]).await;
        let lib = push(&f, "many/lib", (1, None), &[("flake.nix", NIX)]).await;
        let mut lock: JsonValue = serde_json::from_str(&flake_lock(&f, "many/lib", &lib)).unwrap();
        for at in 0..500 {
            let key = format!("n{at}");
            lock["nodes"]["root"]["inputs"][&key] = json!(key);
            lock["nodes"][&key] = lock["nodes"]["lib"].clone();
        }
        push(
            &f,
            "many/app",
            (1, None),
            &[("flake.lock", &lock.to_string())],
        )
        .await;
        let count = async || {
            let sql = "SELECT count(*) FROM shelter_input_dependents";
            let row = f
                .state
                .db
                .query_one_raw(statement(sql, []))
                .await
                .unwrap()
                .unwrap();
            row.try_get_by_index::<i64>(0).unwrap()
        };
        let indexed = count().await;
        assert_eq!(indexed, shelter_proto::pins::MAX_LISTED_INPUTS as i64);

        f.state
            .db
            .execute_raw(statement(
                "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                 INSERT INTO shelter_input_dependents
                 SELECT l.id, a.id, 'more' || i, ?, 0 FROM n
                 JOIN projects l ON l.path = 'many/lib' JOIN projects a ON a.path = 'many/app'",
                [hex::encode(&lib).into()],
            ))
            .await
            .unwrap();
        let view = dependents(&f, Some(&f.alice.id), "many/lib").await;
        assert_eq!((view.dependents.len(), view.more), (MAX_DEPENDENTS, true));
    }

    #[tokio::test]
    async fn a_dry_run_pins_the_commit_with_its_inputs_in_both_kinds_of_lock_files() {
        let f = net(&["dry/lib", "dry/app"]).await;
        let lib = push(&f, "dry/lib", (1, None), &[("flake.nix", NIX)]).await;
        let files = [
            ("flake.nix", NIX),
            ("flake.lock", &*flake_lock(&f, "dry/lib", &lib)),
            (TACK_LOCK, &*tack_lock(&f, "dry/lib", &lib)),
        ];
        push(&f, "dry/app", (1, None), &files).await;
        let dep = json!({ "type": "github", "owner": "o", "repo": "dep", "rev": "2".repeat(40) });
        let lock = json!({
            "root": "root",
            "version": 7,
            "nodes": {
                "root": { "inputs": { "dep": "dep" } },
                "dep": { "locked": dep, "original": { "type": "github", "owner": "o", "repo": "dep" } },
            },
        });
        let nix = "{ inputs.dep.url = \"github:o/dep\"; outputs = _: { }; }";
        let files = [("flake.nix", nix), ("flake.lock", &*lock.to_string())];
        let new = hex::encode(push(&f, "dry/lib", (2, Some(&lib)), &files).await);

        let path = |path: &str| ProjectPath::parse(path).unwrap();
        let (_, locks) = repinned(&f.state, &path("dry/lib"), "trunk()", &path("dry/app"))
            .await
            .unwrap();
        assert_eq!(locks.dependency_commit_id, new);
        let read = |at: usize| -> JsonValue { serde_json::from_slice(&locks.files[at].1).unwrap() };
        let flake = read(0);
        assert_eq!(flake["nodes"]["lib"]["locked"]["rev"], new);
        assert_eq!(flake["nodes"]["dep"]["locked"], dep);
        let tack = read(1);
        assert_eq!(locks.files[1].0.as_internal_file_string(), TACK_LOCK);
        assert_eq!(tack["lib"]["rev"], new);
        assert_ne!(tack["lib"]["narHash"], HASH);
        assert!(tack["lib"].get("signedBy").is_none());
        assert_eq!(tack["other"]["rev"], "1".repeat(40));

        let other = repinned(&f.state, &path("dry/app"), "trunk()", &path("dry/lib")).await;
        assert_eq!(other.err().unwrap().code, "dependency_not_pinned");
    }

    #[tokio::test]
    async fn a_cleanup_proposal_changes_both_files() {
        let f = net(&["clean/app"]).await;
        let files = [
            (
                "flake.nix",
                include_str!("../tests/flake_lock/copies.before.nix"),
            ),
            (
                "flake.lock",
                include_str!("../tests/flake_lock/copies.before.lock"),
            ),
        ];
        push(&f, "clean/app", (1, None), &files).await;
        let path = f.project_path();
        let opened = open_follows_cleanup(&f.state, &f.alice.user.id, &path)
            .await
            .unwrap();
        assert_eq!(opened.deduplicated_edges, 6);
        let revisions = f.revisions(opened.proposal_number.into()).await;
        let head = rows::commit_id(&revisions[0].head_commit_id).unwrap();
        let snapshot = f.state.registry.snapshot(&path).await.unwrap();
        for (name, after) in [
            (
                "flake.nix",
                include_str!("../tests/flake_lock/copies.after.nix"),
            ),
            (
                "flake.lock",
                include_str!("../tests/flake_lock/copies.after.lock"),
            ),
        ] {
            let text = flake_lock::read_text(&snapshot, &head, name)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(text, after);
        }
        // A second click finds the same proposal.
        let again = open_follows_cleanup(&f.state, &f.alice.user.id, &path)
            .await
            .unwrap();
        assert_eq!(again.proposal_number, opened.proposal_number);
    }
}
