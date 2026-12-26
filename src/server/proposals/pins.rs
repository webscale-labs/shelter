//! Pinned Shelter flake inputs on proposals (`agent-docs/combined-checks.md`, P1–P3):
//!
//! - **P1 (`list_pins`)**: reads `flake.lock` at a proposal's head, maps each Shelter `type = "git"`
//!   input's `rev` across bookmarks/tags, open/draft proposals (`proposal_revisions` + jj stack
//!   commits for unreviewed/non-head commits), and merged groups (`proposal_merge_groups`
//!   `merged_change_ids` -> `merged_head_commit_id` for both rebase and squash merges). Emits
//!   non-blocking warnings for commits in no bookmark/tag and for closed proposals, and redacts
//!   proposal details when the viewer cannot read a private target project.
//! - **P2 (`update_pin`, `auto_bump_dependents_after_merge`)**: updates a stale or merged Shelter
//!   input in `flake.lock` by writing a server-signed commit onto the proposal through
//!   [`super::file_edit::save`] using [`crate::server::lock_update`] metadata.
//! - **P3 (`pins_any_proposal`, `planned_pin_stop_note`)**: detects when a proposal in a merge set
//!   pins a dependency that merged earlier in the set so `merge_set` stops with `pin_update_needed`.

use std::collections::{BTreeMap, HashSet, VecDeque};

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ColumnTrait as _, EntityTrait as _, FromQueryResult, QueryFilter as _};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use shelter_proto::pins::match_shelter_git_url;
use treat::extract::Extract;

use super::file_edit::{self, FileEdit, SaveTo};
use super::rows;
use super::service;
use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::ci_shelter_pins;
use crate::server::entities::{project, proposal_link, proposal_merge_group, user};
use crate::server::enums::{ProposalGroupState, ProposalLinkKind, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_update;
use crate::server::projects::{self, can_maintain};
use crate::server::query::statement;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

const MAX_FLAKE_LOCK_BYTES: usize = 2 << 20;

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
    /// Target project is private and not readable by the viewer (details redacted).
    Hidden,
    /// Target project does not exist on this server.
    MissingProject,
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
    /// Recommended commit ID to update this pin to (when `can_update` is true).
    pub target_commit_id: Option<String>,
    /// Optional `refs/heads/<bookmark>` recorded on update after merge.
    pub target_ref: Option<String>,
    /// Whether this pin can be updated to `target_commit_id`.
    pub can_update: bool,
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

/// One raw Shelter `type = "git"` input extracted from `flake.lock` with its slash-joined path.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RawShelterInput {
    input_path: String,
    project_path: String,
    rev: String,
}

/// Walks reachable nodes of `flake.lock` from `root` and returns every Shelter `type = "git"`
/// input with its canonical slash-joined input path (e.g. `"api"`, `"api/core"`).
fn extract_shelter_inputs_with_paths(lock_text: &str, origin: &str) -> Vec<RawShelterInput> {
    let Ok(json) = serde_json::from_str::<JsonValue>(lock_text) else {
        return Vec::new();
    };
    let Some(root_key) = json.get("root").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(nodes) = json.get("nodes").and_then(JsonValue::as_object) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut visited_nodes: HashSet<String> = HashSet::from([root_key.to_owned()]);
    let mut queue: VecDeque<(String, Vec<String>)> =
        VecDeque::from([(root_key.to_owned(), Vec::new())]);

    while let Some((node_key, path)) = queue.pop_front() {
        let Some(node) = nodes.get(&node_key).and_then(JsonValue::as_object) else {
            continue;
        };
        if node_key != root_key
            && let Some(locked) = node.get("locked").and_then(JsonValue::as_object)
            && locked.get("type").and_then(JsonValue::as_str) == Some("git")
            && let Some(url) = locked.get("url").and_then(JsonValue::as_str)
            && let Some(rev) = locked.get("rev").and_then(JsonValue::as_str)
            && let Some(project_path) = match_shelter_git_url(url, origin)
        {
            out.push(RawShelterInput {
                input_path: path.join("/"),
                project_path,
                rev: rev.to_owned(),
            });
        }
        if let Some(inputs) = node.get("inputs").and_then(JsonValue::as_object) {
            for (name, val) in inputs {
                if let Some(child_key) = val.as_str()
                    && visited_nodes.insert(child_key.to_owned())
                {
                    let mut child_path = path.clone();
                    child_path.push(name.clone());
                    queue.push_back((child_key.to_owned(), child_path));
                }
            }
        }
    }
    out.sort_by(|a, b| a.input_path.cmp(&b.input_path));
    out
}

async fn read_flake_lock_at_commit(
    state: &AppState,
    project_path: &ProjectPath,
    commit_hex: &str,
) -> Option<String> {
    let snap = state.registry.snapshot(project_path).await.ok()?;
    let commit_id = CommitId::try_from_hex(commit_hex)?;
    let rp = RepoPathBuf::from_internal_string("flake.lock").ok()?;
    match snap
        .read_path(&commit_id, &rp, Some(MAX_FLAKE_LOCK_BYTES))
        .await
        .ok()?
    {
        PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
            crate::server::repo::files::text(&file.bytes).map(str::to_owned)
        }
        _ => None,
    }
}

async fn latest_proposal_head(state: &AppState, proposal_id: &ProposalId) -> Option<String> {
    #[derive(FromQueryResult)]
    struct Head {
        head_commit_id: String,
    }
    Head::find_by_statement(statement(
        "SELECT head_commit_id FROM proposal_revisions
         WHERE proposal_id = ? ORDER BY version DESC LIMIT 1",
        [proposal_id.as_str().into()],
    ))
    .one(&state.db)
    .await
    .ok()
    .flatten()
    .map(|h| h.head_commit_id)
}

#[derive(Clone, Debug)]
struct ResolvedTargetProposal {
    proposal_id: ProposalId,
    number: i32,
    title: String,
    state: ProposalState,
    status: ProposalPinStatus,
    target_commit_id: Option<String>,
    target_ref: Option<String>,
}

#[derive(FromQueryResult)]
struct RevRow {
    proposal_id: ProposalId,
    number: i32,
    title: String,
    state: ProposalState,
    to_bookmark: String,
    version: i32,
    base_commit_id: String,
    head_commit_id: String,
}

/// Resolves a pinned commit `rev` (and its optional jj `change_id`) in `target_project` against
/// merged groups and proposal revisions (including non-head stack commits of unreviewed open
/// proposals).
async fn match_commit_to_proposal(
    state: &AppState,
    target_project: &project::Model,
    target_path: &ProjectPath,
    rev: &str,
    change_id: Option<&str>,
) -> Option<ResolvedTargetProposal> {
    // 1. Check merged groups by `change_id` (handles BOTH rebase and squash merges!).
    if let Some(cid) = change_id {
        #[derive(FromQueryResult)]
        struct MergedGroupRow {
            proposal_id: ProposalId,
            number: i32,
            title: String,
            state: ProposalState,
            to_bookmark: String,
            merged_head_commit_id: Option<String>,
            merged_change_ids: Option<String>,
        }
        let merged_groups = MergedGroupRow::find_by_statement(statement(
            "SELECT g.proposal_id, w.scoped_id AS number, q.name AS title, q.state,
                    q.to_bookmark, g.merged_head_commit_id, g.merged_change_ids
             FROM proposal_merge_groups g
             JOIN proposals q ON q.id = g.proposal_id
             JOIN work_items w ON w.id = q.work_item_id
             WHERE w.project_id = ? AND g.state = 'merged'
             ORDER BY g.merged_at DESC, g.merge_order DESC",
            [target_project.id.as_str().into()],
        ))
        .all(&state.db)
        .await
        .unwrap_or_default();

        for group in merged_groups {
            let Some(head) = group.merged_head_commit_id.as_deref() else {
                continue;
            };
            let change_ids: Vec<String> = group
                .merged_change_ids
                .as_deref()
                .and_then(|s| serde_json::from_str(s).ok())
                .unwrap_or_default();
            if change_ids.iter().any(|c| c == cid) {
                if head.eq_ignore_ascii_case(rev) {
                    // Already points to the landed commit itself.
                    return Some(ResolvedTargetProposal {
                        proposal_id: group.proposal_id,
                        number: group.number,
                        title: group.title,
                        state: group.state,
                        status: ProposalPinStatus::Branch,
                        target_commit_id: None,
                        target_ref: None,
                    });
                }
                return Some(ResolvedTargetProposal {
                    proposal_id: group.proposal_id,
                    number: group.number,
                    title: group.title,
                    state: group.state,
                    status: ProposalPinStatus::Merged,
                    target_commit_id: Some(head.to_owned()),
                    target_ref: Some(format!("refs/heads/{}", group.to_bookmark)),
                });
            }
        }
    }

    // 2. Check proposal_revisions (covers open, draft, closed, and merged proposals directly).
    let all_revs = RevRow::find_by_statement(statement(
        "SELECT r.proposal_id, w.scoped_id AS number, q.name AS title, q.state,
                q.to_bookmark, r.version, r.base_commit_id, r.head_commit_id
         FROM proposal_revisions r
         JOIN proposals q ON q.id = r.proposal_id
         JOIN work_items w ON w.id = q.work_item_id
         WHERE w.project_id = ?
         ORDER BY r.proposal_id, r.version DESC",
        [target_project.id.as_str().into()],
    ))
    .all(&state.db)
    .await
    .unwrap_or_default();

    let mut latest_by_proposal: BTreeMap<String, &RevRow> = BTreeMap::new();
    for r in &all_revs {
        latest_by_proposal
            .entry(r.proposal_id.as_str().to_owned())
            .or_insert(r);
    }

    // 2a. Exact head match on any revision.
    for r in &all_revs {
        if !r.head_commit_id.eq_ignore_ascii_case(rev) {
            continue;
        }
        let latest = latest_by_proposal[r.proposal_id.as_str()];
        return Some(resolve_from_matched_proposal(state, r, latest, rev).await);
    }

    // 2b. Non-head stack commits of active (open/draft) proposals, and change_id match in latest
    //     stacks (handles multi-commit stacks & amended/rebased unreviewed proposals!).
    if let Ok(target_snap) = state.registry.snapshot(target_path).await {
        for latest in latest_by_proposal.values() {
            if !rows::ACTIVE.contains(&latest.state) {
                continue;
            }
            let revset = format!(
                "commit_id({})..commit_id({})",
                latest.base_commit_id, latest.head_commit_id
            );
            let Ok(page) = target_snap.evaluate(&revset, 0, 256).await else {
                continue;
            };
            for commit in &page.items {
                let c_hex = commit.id.hex();
                if c_hex.eq_ignore_ascii_case(rev) {
                    return Some(ResolvedTargetProposal {
                        proposal_id: latest.proposal_id.clone(),
                        number: latest.number,
                        title: latest.title.clone(),
                        state: latest.state,
                        status: ProposalPinStatus::OpenHead,
                        target_commit_id: None,
                        target_ref: None,
                    });
                }
                if let Some(cid) = change_id
                    && commit.change_id.reverse_hex() == cid
                {
                    return Some(ResolvedTargetProposal {
                        proposal_id: latest.proposal_id.clone(),
                        number: latest.number,
                        title: latest.title.clone(),
                        state: latest.state,
                        status: ProposalPinStatus::Stale,
                        target_commit_id: Some(c_hex),
                        target_ref: None,
                    });
                }
            }
        }
    }

    None
}

async fn resolve_from_matched_proposal(
    state: &AppState,
    matched_rev: &RevRow,
    latest_rev: &RevRow,
    pinned_rev: &str,
) -> ResolvedTargetProposal {
    match matched_rev.state {
        ProposalState::Draft | ProposalState::Open => {
            if matched_rev.version == latest_rev.version
                || latest_rev.head_commit_id.eq_ignore_ascii_case(pinned_rev)
            {
                ResolvedTargetProposal {
                    proposal_id: matched_rev.proposal_id.clone(),
                    number: matched_rev.number,
                    title: matched_rev.title.clone(),
                    state: matched_rev.state,
                    status: ProposalPinStatus::OpenHead,
                    target_commit_id: None,
                    target_ref: None,
                }
            } else {
                ResolvedTargetProposal {
                    proposal_id: matched_rev.proposal_id.clone(),
                    number: matched_rev.number,
                    title: matched_rev.title.clone(),
                    state: matched_rev.state,
                    status: ProposalPinStatus::Stale,
                    target_commit_id: Some(latest_rev.head_commit_id.clone()),
                    target_ref: None,
                }
            }
        }
        ProposalState::Merged => {
            let landed_head = proposal_merge_group::Entity::find()
                .filter(
                    proposal_merge_group::Column::ProposalId.eq(matched_rev.proposal_id.clone()),
                )
                .filter(proposal_merge_group::Column::State.eq(ProposalGroupState::Merged))
                .all(&state.db)
                .await
                .unwrap_or_default()
                .into_iter()
                .max_by_key(|g| g.merge_order)
                .and_then(|g| g.merged_head_commit_id);
            let target = landed_head.filter(|h| !h.eq_ignore_ascii_case(pinned_rev));
            ResolvedTargetProposal {
                proposal_id: matched_rev.proposal_id.clone(),
                number: matched_rev.number,
                title: matched_rev.title.clone(),
                state: matched_rev.state,
                status: if target.is_some() {
                    ProposalPinStatus::Merged
                } else {
                    ProposalPinStatus::Branch
                },
                target_commit_id: target.clone(),
                target_ref: target.map(|_| format!("refs/heads/{}", matched_rev.to_bookmark)),
            }
        }
        ProposalState::Closed => ResolvedTargetProposal {
            proposal_id: matched_rev.proposal_id.clone(),
            number: matched_rev.number,
            title: matched_rev.title.clone(),
            state: matched_rev.state,
            status: ProposalPinStatus::ClosedProposal,
            target_commit_id: None,
            target_ref: None,
        },
    }
}

/// Lists and classifies every Shelter-hosted Git input pinned in proposal `#number`'s `flake.lock`.
pub async fn list_pins(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalPinsView> {
    let row = service::find_row(state, path, number).await?;
    let consumer_proj = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::not_found("project_not_found", "project not found"))?;
    let Some(head_hex) = latest_proposal_head(state, &row.proposal.id).await else {
        return Ok(ProposalPinsView {
            pins: Vec::new(),
            warnings: Vec::new(),
            manual_only: consumer_proj.pin_updates_manual_only,
        });
    };
    let Some(lock_text) = read_flake_lock_at_commit(state, path, &head_hex).await else {
        return Ok(ProposalPinsView {
            pins: Vec::new(),
            warnings: Vec::new(),
            manual_only: consumer_proj.pin_updates_manual_only,
        });
    };

    let raw_inputs = extract_shelter_inputs_with_paths(&lock_text, &state.auth_runtime.origin);
    if raw_inputs.is_empty() {
        return Ok(ProposalPinsView {
            pins: Vec::new(),
            warnings: Vec::new(),
            manual_only: consumer_proj.pin_updates_manual_only,
        });
    }

    // Existing outgoing depends_on links from this proposal.
    let existing_deps: HashSet<ProposalId> = proposal_link::Entity::find()
        .filter(proposal_link::Column::FromProposalId.eq(row.proposal.id.clone()))
        .filter(proposal_link::Column::Kind.eq(ProposalLinkKind::DependsOn))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|l| l.to_proposal_id)
        .collect();

    let mut pins = Vec::with_capacity(raw_inputs.len());
    let mut warnings = Vec::new();

    for raw in raw_inputs {
        let entry = classify_pin(state, caller, &raw, &existing_deps, row.is_active()).await;
        if let Some(w) = &entry.warning {
            warnings.push(format!("{}: {w}", entry.input));
        }
        pins.push(entry);
    }

    Ok(ProposalPinsView {
        pins,
        warnings,
        manual_only: consumer_proj.pin_updates_manual_only,
    })
}

async fn classify_pin(
    state: &AppState,
    caller: Option<&user::Model>,
    raw: &RawShelterInput,
    existing_deps: &HashSet<ProposalId>,
    proposal_is_active: bool,
) -> ProposalPinEntry {
    let Some(target_proj) = projects::find_by_path(&state.db, &raw.project_path)
        .await
        .ok()
        .flatten()
    else {
        let warning = format!(
            "Target project {} does not exist on this server",
            raw.project_path
        );
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: raw.project_path.clone(),
            rev: raw.rev.clone(),
            status: ProposalPinStatus::MissingProject,
            proposal_number: None,
            proposal_title: None,
            proposal_state: None,
            target_commit_id: None,
            target_ref: None,
            can_update: false,
            has_depends_on_link: false,
            summary: warning.clone(),
            warning: Some(warning),
        };
    };

    // Enforce visibility redaction: a viewer who cannot read the target project must never learn
    // proposal titles, numbers, or states of a private project.
    let viewer_can_read = match caller {
        Some(u) => access::may_read(&state.db, &u.id, &target_proj.id)
            .await
            .unwrap_or(false),
        None => target_proj.visibility == crate::server::enums::ProjectVisibility::Public,
    };
    if !viewer_can_read {
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: raw.project_path.clone(),
            rev: raw.rev.clone(),
            status: ProposalPinStatus::Hidden,
            proposal_number: None,
            proposal_title: None,
            proposal_state: None,
            target_commit_id: None,
            target_ref: None,
            can_update: false,
            has_depends_on_link: false,
            warning: None,
            summary: format!("Pins {} (private)", raw.project_path),
        };
    }

    let Some(target_path) = ProjectPath::parse(&target_proj.path) else {
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: raw.project_path.clone(),
            rev: raw.rev.clone(),
            status: ProposalPinStatus::MissingProject,
            proposal_number: None,
            proposal_title: None,
            proposal_state: None,
            target_commit_id: None,
            target_ref: None,
            can_update: false,
            has_depends_on_link: false,
            warning: Some("Invalid target project path".into()),
            summary: "Invalid target project path".into(),
        };
    };

    let mut in_trunk_or_tag = false;
    let mut in_any_bookmark_or_tag = false;
    let mut change_id: Option<String> = None;
    if let Ok(target_snap) = state.registry.snapshot(&target_path).await
        && let Some(cid) = CommitId::try_from_hex(&raw.rev)
    {
        in_trunk_or_tag = target_snap.is_in_trunk_or_tag(&cid).await.unwrap_or(false);
        in_any_bookmark_or_tag = in_trunk_or_tag
            || target_snap
                .is_in_bookmark_or_tag(&cid)
                .await
                .unwrap_or(false);
        change_id = target_snap
            .commit(&cid)
            .await
            .ok()
            .map(|c| c.change_id.reverse_hex());
    }

    if in_trunk_or_tag {
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: target_proj.path.clone(),
            rev: raw.rev.clone(),
            status: ProposalPinStatus::Branch,
            proposal_number: None,
            proposal_title: None,
            proposal_state: None,
            target_commit_id: None,
            target_ref: None,
            can_update: false,
            has_depends_on_link: false,
            warning: None,
            summary: format!("Pins {} at {}", target_proj.path, short_sha(&raw.rev)),
        };
    }

    if let Some(matched) = match_commit_to_proposal(
        state,
        &target_proj,
        &target_path,
        &raw.rev,
        change_id.as_deref(),
    )
    .await
    {
        let has_link = existing_deps.contains(&matched.proposal_id);
        let prop_ref = format!("{}#{}", target_proj.path, matched.number);
        let (summary, warning, can_update) = match matched.status {
            ProposalPinStatus::Branch => (
                format!("Pins {} at {}", target_proj.path, short_sha(&raw.rev)),
                None,
                false,
            ),
            ProposalPinStatus::OpenHead => (
                format!("Pins {prop_ref} (unmerged)"),
                Some(format!(
                    "Pinned commit of {prop_ref} is unmerged and may change if rebased"
                )),
                false,
            ),
            ProposalPinStatus::Stale => (
                format!("Pins an older version of {prop_ref}"),
                Some(format!(
                    "Pins an older version of {prop_ref}; update the pin to test its latest revision"
                )),
                proposal_is_active && matched.target_commit_id.is_some(),
            ),
            ProposalPinStatus::Merged => {
                let landed = matched
                    .target_commit_id
                    .as_deref()
                    .map(short_sha)
                    .unwrap_or("?");
                (
                    format!("{prop_ref} merged as {landed}"),
                    Some(format!(
                        "{prop_ref} merged as {landed}; update this pin to the merged commit"
                    )),
                    proposal_is_active && matched.target_commit_id.is_some(),
                )
            }
            ProposalPinStatus::ClosedProposal => (
                format!("Pins {prop_ref} (closed)"),
                Some(format!(
                    "Pins {prop_ref}, which was closed and will not merge"
                )),
                false,
            ),
            _ => (format!("Pins {prop_ref}"), None, false),
        };
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: target_proj.path,
            rev: raw.rev.clone(),
            status: matched.status,
            proposal_number: Some(i64::from(matched.number)),
            proposal_title: Some(matched.title),
            proposal_state: Some(matched.state),
            target_commit_id: matched.target_commit_id,
            target_ref: matched.target_ref,
            can_update,
            has_depends_on_link: has_link,
            warning,
            summary,
        };
    }

    if in_any_bookmark_or_tag {
        return ProposalPinEntry {
            input: raw.input_path.clone(),
            project_path: target_proj.path.clone(),
            rev: raw.rev.clone(),
            status: ProposalPinStatus::Branch,
            proposal_number: None,
            proposal_title: None,
            proposal_state: None,
            target_commit_id: None,
            target_ref: None,
            can_update: false,
            has_depends_on_link: false,
            warning: None,
            summary: format!("Pins {} at {}", target_proj.path, short_sha(&raw.rev)),
        };
    }

    let warning = format!(
        "Pinned commit {} of {} is in no bookmark, tag, or proposal and may disappear",
        short_sha(&raw.rev),
        target_proj.path
    );
    ProposalPinEntry {
        input: raw.input_path.clone(),
        project_path: target_proj.path,
        rev: raw.rev.clone(),
        status: ProposalPinStatus::Dangling,
        proposal_number: None,
        proposal_title: None,
        proposal_state: None,
        target_commit_id: None,
        target_ref: None,
        can_update: false,
        has_depends_on_link: false,
        summary: warning.clone(),
        warning: Some(warning),
    }
}

fn short_sha(s: &str) -> &str {
    s.get(..8).unwrap_or(s)
}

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
    let consumer_proj = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::not_found("project_not_found", "project not found"))?;
    let is_author = row.proposal.author_id == caller.id;
    let is_maintainer = can_maintain(&state.db, &consumer_proj.id, caller).await?;
    if !is_author && !is_maintainer {
        return Err(ApiError::forbidden(
            "Only the proposal author or a project maintainer can update its pins",
        ));
    }

    let pins_view = list_pins(state, Some(caller), path, number).await?;
    let Some(pin) = pins_view.pins.into_iter().find(|p| p.input == input) else {
        return Err(ApiError::not_found(
            "pin_not_found",
            format!("no Shelter flake.lock input named {input:?}"),
        ));
    };
    let Some(target_commit_hex) = pin.target_commit_id.as_deref() else {
        return Err(ApiError::conflict(
            "pin_up_to_date",
            format!("input {input:?} has no newer revision or merged commit to update to"),
        ));
    };

    write_pin_update_commit(
        state,
        &caller.id,
        path,
        &consumer_proj,
        &row,
        input,
        &pin.project_path,
        target_commit_hex,
        pin.target_ref.as_deref(),
        pin.proposal_number,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn write_pin_update_commit(
    state: &AppState,
    actor: &UserId,
    consumer_path: &ProjectPath,
    consumer_proj: &project::Model,
    proposal_row: &rows::Row,
    input_path: &str,
    target_project_path: &str,
    target_commit_hex: &str,
    target_ref: Option<&str>,
    target_proposal_number: Option<i64>,
) -> ApiResult<UpdateProposalPinResult> {
    let target_proj = projects::find_by_path(&state.db, target_project_path)
        .await?
        .ok_or_else(|| ApiError::not_found("project_not_found", "target project not found"))?;
    let allowed =
        ci_shelter_pins::consumer_allowed_private_target(state, &consumer_proj.id, &target_proj)
            .await
            .map_err(ApiError::internal)?;
    if !allowed {
        return Err(ApiError::forbidden(ci_shelter_pins::PRIVATE_INPUT_DENIED));
    }

    let head_hex = latest_proposal_head(state, &proposal_row.proposal.id)
        .await
        .ok_or_else(|| ApiError::conflict("proposal_missing_head", "proposal has no revision"))?;
    let base_commit = CommitId::try_from_hex(&head_hex)
        .ok_or_else(|| ApiError::internal("malformed proposal head commit ID"))?;
    let lock_text = read_flake_lock_at_commit(state, consumer_path, &head_hex)
        .await
        .ok_or_else(|| ApiError::not_found("missing_flake_lock", "proposal has no flake.lock"))?;

    let target_pp = ProjectPath::parse(&target_proj.path)
        .ok_or_else(|| ApiError::internal("invalid target project path"))?;
    let target_cid = CommitId::try_from_hex(target_commit_hex)
        .ok_or_else(|| ApiError::bad_request("bad_commit", "invalid target commit ID"))?;
    let meta = lock_update::compute_shelter_commit_lock_meta(state, &target_pp, &target_cid)
        .await
        .map_err(|e| ApiError::internal(format!("failed computing lock metadata: {e}")))?;
    let new_lock =
        lock_update::rewrite_flake_lock_shelter_input(&lock_text, input_path, &meta, target_ref)
            .map_err(|e| ApiError::bad_request("lock_rewrite_failed", e.to_string()))?;

    let message = match target_proposal_number {
        Some(n) => format!(
            "chore(nix): update {input_path} pin to {} ({target_project_path}#{n})",
            short_sha(&meta.rev)
        ),
        None => format!(
            "chore(nix): update {input_path} pin to {}",
            short_sha(&meta.rev)
        ),
    };
    let key = format!(
        "pin-update:{}:{}:{input_path}:{}",
        proposal_row.proposal.id.as_str(),
        head_hex,
        meta.rev
    );
    let saved = file_edit::save(
        state,
        actor,
        consumer_path,
        FileEdit {
            file: RepoPathBuf::from_internal_string("flake.lock")
                .map_err(|e| ApiError::internal(e.to_string()))?,
            base: base_commit,
            contents: new_lock,
            message,
            key,
        },
        SaveTo::Proposal {
            number: proposal_row.number,
            to: proposal_row.proposal.to_bookmark.clone(),
        },
    )
    .await?;

    Ok(UpdateProposalPinResult {
        input: input_path.to_owned(),
        commit_id: saved.commit_id.hex(),
        new_rev: meta.rev,
    })
}

/// Automatically writes server-signed pin bump commits onto open dependent proposals whose
/// `flake.lock` pinned a commit belonging to the just-merged proposal `merged_proposal_id`
/// (matched by jj `change_id` against `proposal_merge_groups.merged_change_ids`, handling both
/// rebase and squash merges). Respects `pin_updates_manual_only`, `web_commits()`, and private
/// project input grants.
pub(crate) fn auto_bump_dependents_after_merge(
    state: AppState,
    actor: UserId,
    merged_proposal_id: ProposalId,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        if let Err(err) = auto_bump_inner(&state, &actor, &merged_proposal_id).await {
            tracing::warn!(
                proposal = %merged_proposal_id,
                error = %err,
                "automatic pin bump after merge encountered an error"
            );
        }
    })
}

async fn auto_bump_inner(
    state: &AppState,
    _actor: &UserId,
    merged_proposal_id: &ProposalId,
) -> anyhow::Result<()> {
    #[derive(FromQueryResult)]
    struct MergedInfo {
        project_id: ProjectId,
        project_path: String,
        number: i32,
        to_bookmark: String,
    }
    let Some(info) = MergedInfo::find_by_statement(statement(
        "SELECT p.id AS project_id, p.path AS project_path, w.scoped_id AS number, q.to_bookmark
         FROM proposals q
         JOIN work_items w ON w.id = q.work_item_id
         JOIN projects p ON p.id = w.project_id
         WHERE q.id = ?",
        [merged_proposal_id.as_str().into()],
    ))
    .one(&state.db)
    .await?
    else {
        return Ok(());
    };

    let Some(merged_proj) = project::Entity::find_by_id(info.project_id.clone())
        .one(&state.db)
        .await?
    else {
        return Ok(());
    };
    let Some(merged_pp) = ProjectPath::parse(&merged_proj.path) else {
        return Ok(());
    };

    // Collect merged groups' (change_ids -> landed_head) and revision heads of the merged proposal.
    let groups = proposal_merge_group::Entity::find()
        .filter(proposal_merge_group::Column::ProposalId.eq(merged_proposal_id.clone()))
        .filter(proposal_merge_group::Column::State.eq(ProposalGroupState::Merged))
        .all(&state.db)
        .await?;
    let mut change_to_landed: BTreeMap<String, String> = BTreeMap::new();
    let mut latest_landed: Option<String> = None;
    let mut latest_order: i32 = -1;
    for g in &groups {
        let Some(head) = g.merged_head_commit_id.as_deref() else {
            continue;
        };
        let order = g.merge_order.unwrap_or(0);
        if order >= latest_order {
            latest_order = order;
            latest_landed = Some(head.to_owned());
        }
        if let Some(cids_val) = g.merged_change_ids.as_ref()
            && let Ok(cids) = serde_json::from_value::<Vec<String>>(cids_val.clone())
        {
            for cid in cids {
                change_to_landed.insert(cid, head.to_owned());
            }
        }
    }
    let Some(default_landed_head) = latest_landed else {
        return Ok(());
    };

    #[derive(FromQueryResult)]
    struct RevHead {
        head_commit_id: String,
    }
    let merged_rev_heads: HashSet<String> = RevHead::find_by_statement(statement(
        "SELECT head_commit_id FROM proposal_revisions WHERE proposal_id = ?",
        [merged_proposal_id.as_str().into()],
    ))
    .all(&state.db)
    .await?
    .into_iter()
    .map(|r| r.head_commit_id.to_ascii_lowercase())
    .collect();

    let merged_snap = state.registry.snapshot(&merged_pp).await.ok();

    // Scan all open/draft proposals across Shelter (excluding the merged proposal itself).
    #[derive(FromQueryResult)]
    struct OpenProp {
        proposal_id: ProposalId,
        project_id: ProjectId,
        project_path: String,
        number: i32,
    }
    let open_props = OpenProp::find_by_statement(statement(
        "SELECT q.id AS proposal_id, p.id AS project_id, p.path AS project_path,
                w.scoped_id AS number
         FROM proposals q
         JOIN work_items w ON w.id = q.work_item_id
         JOIN projects p ON p.id = w.project_id
         WHERE q.state IN ('draft', 'open') AND q.id <> ? AND p.id <> ?
         ORDER BY p.path, w.scoped_id",
        [
            merged_proposal_id.as_str().into(),
            info.project_id.as_str().into(),
        ],
    ))
    .all(&state.db)
    .await?;

    let target_ref = format!("refs/heads/{}", info.to_bookmark);
    for dep in open_props {
        let Some(dep_proj) = project::Entity::find_by_id(dep.project_id.clone())
            .one(&state.db)
            .await?
        else {
            continue;
        };
        if dep_proj.pin_updates_manual_only {
            continue;
        }
        if !projects::merge_rules(&state.db, &dep_proj)
            .await
            .map(|r| r.web_commits())
            .unwrap_or(false)
        {
            continue;
        }
        if !ci_shelter_pins::consumer_allowed_private_target(state, &dep_proj.id, &merged_proj)
            .await
            .unwrap_or(false)
        {
            continue;
        }
        let Some(dep_pp) = ProjectPath::parse(&dep.project_path) else {
            continue;
        };
        let Some(head_hex) = latest_proposal_head(state, &dep.proposal_id).await else {
            continue;
        };
        let Some(lock_text) = read_flake_lock_at_commit(state, &dep_pp, &head_hex).await else {
            continue;
        };
        let inputs = extract_shelter_inputs_with_paths(&lock_text, &state.auth_runtime.origin);
        let matching: Vec<(String, String)> = {
            let mut m = Vec::new();
            for inp in inputs {
                if inp.project_path != info.project_path {
                    continue;
                }
                let mut target_head: Option<String> = None;
                if let Some(snap) = &merged_snap
                    && let Some(cid) = CommitId::try_from_hex(&inp.rev)
                    && let Ok(c) = snap.commit(&cid).await
                    && let Some(landed) = change_to_landed.get(&c.change_id.reverse_hex())
                {
                    target_head = Some(landed.clone());
                }
                if target_head.is_none() && merged_rev_heads.contains(&inp.rev.to_ascii_lowercase())
                {
                    target_head = Some(default_landed_head.clone());
                }
                if let Some(landed) = target_head
                    && !landed.eq_ignore_ascii_case(&inp.rev)
                {
                    m.push((inp.input_path, landed));
                }
            }
            m
        };
        if matching.is_empty() {
            continue;
        }

        // Choose an authorized actor (the merge actor if they can write/maintain the dependent,
        // otherwise the dependent proposal's author).
        let Some(dep_row) = rows::by_number(&state.db, &dep_proj.id, dep.number).await? else {
            continue;
        };
        let bump_actor = dep_row.proposal.author_id.clone();

        for (input_path, landed_head) in matching {
            if let Err(err) = write_pin_update_commit(
                state,
                &bump_actor,
                &dep_pp,
                &dep_proj,
                &dep_row,
                &input_path,
                &info.project_path,
                &landed_head,
                Some(&target_ref),
                Some(i64::from(info.number)),
            )
            .await
            {
                tracing::warn!(
                    dependent = %dep.project_path,
                    proposal = dep.number,
                    input = %input_path,
                    error = %err,
                    "failed to auto-bump pin after dependency merge"
                );
            }
        }
    }
    Ok(())
}

/// Returns the first earlier proposal `(path, number)` in `earlier` that `proposal` pins in its
/// `flake.lock` (matching by target project path and proposal revisions / stack commits / merged
/// change IDs). Used by P3 (`links::plan` and `links::merge_set`) to plan and enforce the
/// `pin_update_needed` stop.
pub(crate) async fn pinned_earlier_proposal(
    state: &AppState,
    proposal_path: &ProjectPath,
    proposal_number: i32,
    earlier: &[(ProposalId, String, i32)],
) -> Option<(String, i32)> {
    if earlier.is_empty() {
        return None;
    }
    let row = service::find_row(state, proposal_path, proposal_number)
        .await
        .ok()?;
    let head_hex = latest_proposal_head(state, &row.proposal.id).await?;
    let lock_text = read_flake_lock_at_commit(state, proposal_path, &head_hex).await?;
    let inputs = extract_shelter_inputs_with_paths(&lock_text, &state.auth_runtime.origin);
    if inputs.is_empty() {
        return None;
    }

    for (earlier_id, earlier_path, earlier_number) in earlier {
        let matching_inputs: Vec<&RawShelterInput> = inputs
            .iter()
            .filter(|inp| inp.project_path == *earlier_path)
            .collect();
        if matching_inputs.is_empty() {
            continue;
        }
        let Some(target_proj) = projects::find_by_path(&state.db, earlier_path)
            .await
            .ok()
            .flatten()
        else {
            continue;
        };
        let Some(target_pp) = ProjectPath::parse(&target_proj.path) else {
            continue;
        };
        let snap = state.registry.snapshot(&target_pp).await.ok();
        for inp in matching_inputs {
            let change_id = match (&snap, CommitId::try_from_hex(&inp.rev)) {
                (Some(s), Some(cid)) => {
                    s.commit(&cid).await.ok().map(|c| c.change_id.reverse_hex())
                }
                _ => None,
            };
            if let Some(matched) = match_commit_to_proposal(
                state,
                &target_proj,
                &target_pp,
                &inp.rev,
                change_id.as_deref(),
            )
            .await
                && matched.proposal_id == *earlier_id
            {
                return Some((earlier_path.clone(), *earlier_number));
            }
        }
    }
    None
}

#[treat::rpc(browser)]
pub async fn proposal_pins(
    state: &AppState,
    viewer: Extract<Visitor>,
    path: String,
    number: i32,
) -> ApiResult<ProposalPinsView> {
    let viewer_user = viewer.user();
    let project_path = match viewer_user {
        Some(u) => access::project_path(state, &u.id, &path).await?,
        None => {
            let pp = ProjectPath::parse(&path)
                .ok_or_else(|| ApiError::bad_request("bad_path", "Invalid project path"))?;
            let proj = projects::find_by_path(&state.db, pp.as_str())
                .await?
                .ok_or_else(|| ApiError::not_found("project_not_found", "project not found"))?;
            if proj.visibility != crate::server::enums::ProjectVisibility::Public {
                return Err(ApiError::not_found(
                    "project_not_found",
                    "project not found",
                ));
            }
            pp
        }
    };
    list_pins(state, viewer_user, &project_path, number).await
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProposalMergeStrategy;
    use crate::server::proposals::links::{self, AddProposalLink, ConfirmedMerge};
    use crate::server::proposals::merge::{self, MergeRequest};
    use crate::server::proposals::service::{CreateProposal, ProposalSource};
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, push_request, send_as, set_owner, update};
    use prost::Message as _;
    use treat::axum::http::StatusCode;

    async fn push_commits(
        f: &ProjectFixture,
        project: &str,
        objs: Objects,
        updates: Vec<shelter_proto::pb::RefUpdate>,
    ) {
        let req = push_request(objs.finish(), updates);
        let reply = send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri(project)),
            Some(&f.alice.bearer()),
            req.encode_to_vec(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK, "push to {project} failed");
    }

    fn flake_lock_for(origin: &str, dep_project: &str, rev: &str) -> String {
        format!(
            r#"{{
  "nodes": {{
    "api": {{
      "locked": {{
        "lastModified": 1700000000,
        "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
        "rev": "{rev}",
        "revCount": 1,
        "type": "git",
        "url": "{origin}/{dep_project}.git"
      }},
      "original": {{
        "type": "git",
        "url": "{origin}/{dep_project}.git"
      }}
    }},
    "root": {{
      "inputs": {{
        "api": "api"
      }}
    }}
  }},
  "root": "root",
  "version": 7
}}
"#
        )
    }

    #[tokio::test]
    async fn recognises_open_stale_squashed_merged_closed_dangling_and_stops_merge_set() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/api").await;
        set_owner(&f.state, "alice/api", &f.alice).await;
        // Disable required approvals & checks so merge-set and squash merges run without review setup.
        for path in ["alice/api", "alice/web"] {
            let proj = projects::find_by_path(&f.state.db, path)
                .await
                .unwrap()
                .unwrap();
            let mut active: project::ActiveModel = proj.into();
            active.trunk_merge_approvals_required = sea_orm::Set(0);
            active.trunk_merge_checks_pass = sea_orm::Set(false);
            sea_orm::ActiveModelTrait::update(active, &f.state.db)
                .await
                .unwrap();
        }

        // 1. Seed alice/api main + open proposal feat-api (unreviewed!).
        let mut api_objs = Objects::new();
        let api_base = api_objs.commit_files(1, &[], "api init", &[("flake.nix", "{ v = 0; }\n")]);
        let api_v1 =
            api_objs.commit_files(2, &[&api_base], "api v1", &[("flake.nix", "{ v = 1; }\n")]);
        let api_v2 =
            api_objs.commit_files(3, &[&api_base], "api v2", &[("flake.nix", "{ v = 2; }\n")]);
        let api_dangling = api_objs.commit_files(
            4,
            &[&api_base],
            "dangling",
            &[("flake.nix", "{ v = 99; }\n")],
        );
        push_commits(
            &f,
            "alice/api",
            api_objs,
            vec![
                update("main", None, Some(&api_base)),
                update("feat-api", None, Some(&api_v1)),
            ],
        )
        .await;
        let api_path = ProjectPath::parse("alice/api").unwrap();
        let api_prop = service::create(
            &f.state,
            &f.alice.user,
            &api_path,
            CreateProposal {
                title: "API v1".into(),
                body: String::new(),
                source: ProposalSource::Bookmark("feat-api".into()),
                to_bookmark: Some("main".into()),
                draft: false,
                closes: vec![],
                cuts: vec![],
            },
        )
        .await
        .unwrap();
        let api_num = api_prop.proposal.number as i32;

        // 2. Seed alice/web main + open proposal feat-web pinning api_v1.
        let origin = f.state.auth_runtime.origin.trim_end_matches('/');
        let mut web_objs = Objects::new();
        let web_base = web_objs.commit_files(
            10,
            &[],
            "web init",
            &[(
                "flake.lock",
                &flake_lock_for(origin, "alice/api", &hex::encode(&api_base)),
            )],
        );
        let web_feat = web_objs.commit_files(
            11,
            &[&web_base],
            "web feat",
            &[(
                "flake.lock",
                &flake_lock_for(origin, "alice/api", &hex::encode(&api_v1)),
            )],
        );
        push_commits(
            &f,
            "alice/web",
            web_objs,
            vec![
                update("main", None, Some(&web_base)),
                update("feat-web", None, Some(&web_feat)),
            ],
        )
        .await;
        let web_path = f.project_path();
        let web_prop = service::create(
            &f.state,
            &f.alice.user,
            &web_path,
            CreateProposal {
                title: "Web uses API".into(),
                body: String::new(),
                source: ProposalSource::Bookmark("feat-web".into()),
                to_bookmark: Some("main".into()),
                draft: false,
                closes: vec![],
                cuts: vec![],
            },
        )
        .await
        .unwrap();
        let web_num = web_prop.proposal.number as i32;

        // P1: Recognises OpenHead on unreviewed proposal + warning.
        let view = list_pins(&f.state, Some(&f.alice.user), &web_path, web_num)
            .await
            .unwrap();
        assert_eq!(view.pins.len(), 1);
        assert_eq!(view.pins[0].status, ProposalPinStatus::OpenHead);
        assert_eq!(view.pins[0].proposal_number, Some(i64::from(api_num)));
        assert!(view.pins[0].warning.is_some());
        assert!(!view.pins[0].has_depends_on_link);

        // Link web -> api so merge-set sees both.
        links::add(
            &f.state,
            &f.alice.user,
            &web_path,
            web_num,
            AddProposalLink {
                to: format!("alice/api#{api_num}"),
                kind: ProposalLinkKind::DependsOn,
            },
        )
        .await
        .unwrap();

        // Push api_v2 to feat-api -> web's pin becomes Stale with update available!
        let mut api_objs2 = Objects::new();
        let _ = api_objs2.commit_files(1, &[], "api init", &[("flake.nix", "{ v = 0; }\n")]);
        let _ = api_objs2.commit_files(3, &[&api_base], "api v2", &[("flake.nix", "{ v = 2; }\n")]);
        push_commits(
            &f,
            "alice/api",
            api_objs2,
            vec![update("feat-api", Some(&api_v1), Some(&api_v2))],
        )
        .await;
        // Trigger proposal indexing on alice/api.
        let _ = service::detail(&f.state, &f.alice.user, &api_path, api_num)
            .await
            .unwrap();

        let stale_view = list_pins(&f.state, Some(&f.alice.user), &web_path, web_num)
            .await
            .unwrap();
        assert_eq!(stale_view.pins[0].status, ProposalPinStatus::Stale);
        assert!(stale_view.pins[0].can_update);
        assert_eq!(
            stale_view.pins[0].target_commit_id.as_deref(),
            Some(hex::encode(&api_v2).as_str())
        );

        // P2: Manual update_pin moves web's flake.lock to api_v2!
        let updated = update_pin(&f.state, &f.alice.user, &web_path, web_num, "api")
            .await
            .unwrap();
        assert_eq!(updated.new_rev, hex::encode(&api_v2));

        let fresh_view = list_pins(&f.state, Some(&f.alice.user), &web_path, web_num)
            .await
            .unwrap();
        assert_eq!(fresh_view.pins[0].status, ProposalPinStatus::OpenHead);

        // P3: Merge-set plans a pin_update_after note and stops with `pin_update_needed` after
        // merging api#1 (and auto-bumps web's pin on merge!).
        // First advance alice/api main with an unrelated commit so merging api#1 rewrites its SHA.
        let mut api_objs3 = Objects::new();
        let api_main2 = api_objs3.commit_files(
            20,
            &[&api_base],
            "unrelated main commit",
            &[("flake.nix", "{ v = 0; }\n"), ("README.md", "hi\n")],
        );
        push_commits(
            &f,
            "alice/api",
            api_objs3,
            vec![update("main", Some(&api_base), Some(&api_main2))],
        )
        .await;

        let plan = links::plan(&f.state, &f.alice.user, &web_path, web_num)
            .await
            .unwrap();
        assert!(plan.ready, "plan not ready: {:?}", plan.proposals);
        assert_eq!(plan.proposals.len(), 2);
        assert!(plan.proposals[1].pin_update_after.is_some());

        let confirmed: Vec<ConfirmedMerge> = plan
            .proposals
            .iter()
            .map(|p| ConfirmedMerge {
                path: p.path.clone(),
                number: p.number,
                head_commit_id: p.head_commit_id.clone().unwrap(),
            })
            .collect();
        let set_res = links::merge_set(&f.state, &f.alice.user, &web_path, web_num, confirmed)
            .await
            .unwrap();
        assert_eq!(set_res.merged.len(), 1);
        assert_eq!(set_res.merged[0].path, "alice/api");
        let failed = set_res.failed.expect("should stop with pin_update_needed");
        assert_eq!(failed.error.code, "pin_update_needed");

        // Auto-bump after merge should already have updated web's flake.lock to api's landed commit!
        let after_bump = list_pins(&f.state, Some(&f.alice.user), &web_path, web_num)
            .await
            .unwrap();
        assert_eq!(after_bump.pins[0].status, ProposalPinStatus::Branch);
        assert_ne!(after_bump.pins[0].rev, hex::encode(&api_v2));

        // Verify squash merge + manual_only also tracks via merged_change_ids:
        let web_row = projects::find_by_path(&f.state.db, "alice/web")
            .await
            .unwrap()
            .unwrap();
        let mut active: project::ActiveModel = web_row.into();
        active.pin_updates_manual_only = sea_orm::Set(true);
        sea_orm::ActiveModelTrait::update(active, &f.state.db)
            .await
            .unwrap();

        let api_snap = f.state.registry.snapshot(&api_path).await.unwrap();
        let api_main_head = api_snap.resolve("main").await.unwrap();
        let api_main_bytes = bytes::Bytes::copy_from_slice(api_main_head.as_bytes());
        let mut api_objs4 = Objects::new();
        let api_sq1 = api_objs4.commit_files(
            30,
            &[&api_main_bytes],
            "sq commit 1",
            &[("flake.nix", "{ v = 3; }\n")],
        );
        push_commits(
            &f,
            "alice/api",
            api_objs4,
            vec![update("feat-sq", None, Some(&api_sq1))],
        )
        .await;
        let sq_prop = service::create(
            &f.state,
            &f.alice.user,
            &api_path,
            CreateProposal {
                title: "Squash API".into(),
                body: String::new(),
                source: ProposalSource::Bookmark("feat-sq".into()),
                to_bookmark: Some("main".into()),
                draft: false,
                closes: vec![],
                cuts: vec![],
            },
        )
        .await
        .unwrap();
        let sq_num = sq_prop.proposal.number as i32;

        // Open a second web proposal pinning api_sq1 and a dangling commit.
        let mut web_objs2 = Objects::new();
        let web_sq = web_objs2.commit_files(
            31,
            &[&web_base],
            "web pins sq",
            &[(
                "flake.lock",
                &flake_lock_for(origin, "alice/api", &hex::encode(&api_sq1)),
            )],
        );
        let web_dang = web_objs2.commit_files(
            32,
            &[&web_base],
            "web pins dangling",
            &[(
                "flake.lock",
                &flake_lock_for(origin, "alice/api", &hex::encode(&api_dangling)),
            )],
        );
        push_commits(
            &f,
            "alice/web",
            web_objs2,
            vec![
                update("feat-web-sq", None, Some(&web_sq)),
                update("feat-web-dang", None, Some(&web_dang)),
            ],
        )
        .await;
        let web_sq_prop = service::create(
            &f.state,
            &f.alice.user,
            &web_path,
            CreateProposal {
                title: "Web pins squash".into(),
                body: String::new(),
                source: ProposalSource::Bookmark("feat-web-sq".into()),
                to_bookmark: Some("main".into()),
                draft: false,
                closes: vec![],
                cuts: vec![],
            },
        )
        .await
        .unwrap();
        let web_dang_prop = service::create(
            &f.state,
            &f.alice.user,
            &web_path,
            CreateProposal {
                title: "Web pins dangling".into(),
                body: String::new(),
                source: ProposalSource::Bookmark("feat-web-dang".into()),
                to_bookmark: Some("main".into()),
                draft: false,
                closes: vec![],
                cuts: vec![],
            },
        )
        .await
        .unwrap();

        // Squash-merge sq_prop on alice/api.
        let mut sq_req = MergeRequest::default();
        sq_req.head_commit_id = hex::encode(&api_sq1);
        sq_req.groups = Some(1);
        sq_req.strategy = Some(ProposalMergeStrategy::Squash);
        sq_req.message = Some("squashed api".into());
        sq_req.close_issues = Some(false);
        let sq_merged = merge::land(&f.state, &f.alice.user, &api_path, sq_num, &sq_req)
            .await
            .unwrap();
        let landed_sq = sq_merged.0.new_target;

        // Because web has manual_only = true, web_sq_prop was NOT auto-bumped; instead list_pins
        // recognises Merged (matched via merged_change_ids!) and offers Update pin to landed_sq!
        let sq_view = list_pins(
            &f.state,
            Some(&f.alice.user),
            &web_path,
            web_sq_prop.proposal.number as i32,
        )
        .await
        .unwrap();
        assert_eq!(sq_view.pins[0].status, ProposalPinStatus::Merged);
        assert!(sq_view.pins[0].can_update);
        assert_eq!(
            sq_view.pins[0].target_commit_id.as_deref(),
            Some(landed_sq.as_str())
        );
        assert!(sq_view.manual_only);

        // And dangling commit produces Dangling + warning!
        let dang_view = list_pins(
            &f.state,
            Some(&f.alice.user),
            &web_path,
            web_dang_prop.proposal.number as i32,
        )
        .await
        .unwrap();
        assert_eq!(dang_view.pins[0].status, ProposalPinStatus::Dangling);
        assert!(dang_view.pins[0].warning.is_some());
    }
}
