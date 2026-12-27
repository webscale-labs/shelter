//! The proposal lifecycle: create, edit, draft/ready, close/reopen, cut points, and the reads
//! behind the list and the detail. The REST API ([`crate::server::rest`]) and the Treat RPCs
//! ([`super::rpc`]) call these.
//!
//! - Create, under the project's [`indexer::lock`]: a bookmark proposal needs its bookmark on the
//!   server, and no other draft or open proposal from it (`409 proposal_exists`, checked under
//!   the lock). An anonymous one names its head and the uploaded packs holding it; its stack is
//!   read from the packs before they are published. The packs are checked like those of a push,
//!   before the lock ([`push::check`]), and hold no other new commits (`400 unrelated_commits`).
//!   The target bookmark defaults to the
//!   project's default bookmark and must exist. An empty stack (the head is an ancestor of the
//!   base) is `400 empty_proposal`, an invalid cut `400 bad_cut`, both before anything is
//!   written. The rows (work item with the next scoped number, skipping any number whose `pr-N`
//!   is in the view, proposal, tail group, a group per cut, linked issues) commit in one
//!   transaction; an anonymous proposal then publishes `pr-N` with [`Authority::Server`] (a
//!   failure deletes the rows, unless `pr-N` did publish), the indexer records revision 1, and
//!   its head and base are pinned ([`pin_latest`]), whatever pushes raced the create.
//! - Writes need the author or a maintainer ([`can_maintain`]) (`403 not_allowed`); a merged
//!   proposal is immutable (`409 proposal_merged`). Closing pins the latest revision's head and
//!   base and the live ones (D4), deleting an anonymous proposal's `pr-N` in the same operation
//!   (a bookmark proposal gets a pins-only operation); the row changes after the operation.
//!   Reopening changes the row first, then recreates an anonymous proposal's `pr-N` at the latest
//!   revision's head (a failure reverts the row) and pins the recorded head and base. A crash
//!   between the two leaves an open anonymous proposal without its `pr-N`, which the indexer
//!   closes ([`indexer`]), so either way the row ends up matching the ref. Reopening a bookmark
//!   proposal needs its bookmark. Cut edits need a draft or open proposal and are validated
//!   against the current stack. Each records its event.
//! - Writes hold the project's [`indexer::lock`], so they never interleave with the indexer's
//!   cut reconciliation, and first settle leftover merge intents ([`merge::recover`]).
//! - A new title is one line of text without control characters, at most [`MAX_TITLE_CHARS`] long
//!   (`400 bad_title`), and a description at most [`MAX_BODY_BYTES`] (`400 bad_body`). One that was
//!   stored before these rules stays until it is edited.
//! - Creating and editing go on when the client disconnects ([`merge::uninterrupted`]), so no
//!   proposal is left without its ref.
//! - A draft group stays one when the cuts move: whatever group takes its changes becomes a draft
//!   ([`rows::carried_drafts`]).
//! - Reads evaluate a proposal on one snapshot and the view of the snapshot's operation
//!   ([`snapshot_view`]). Only approvals by maintainers ([`can_maintain`]) count toward
//!   `trunk_merge_approvals_required` (the author's never do); the others are shown. A proposal
//!   it depends on ([`links`]) blocks every group until it has merged.
//! - A proposal belongs to one repository, the project's own or a subproject's, and every function
//!   here but [`list`] takes the path of exactly that one: its rows, stack, and merge rules are
//!   there. [`list`] covers the whole family ([`subprojects::family`]). The issues it closes are
//!   the parent's.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use sea_orm::sea_query::{Expr, ExprTrait, Func, IntoIden, JoinType, Order, TableRef};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, SqlErr,
};
use serde::Deserialize;
use serde_json::json;
use shelter_proto::pb;
use shelter_proto::refs::proposal_ref_name;
use shelter_proto::rest::breaks_line;
use treat::axum::http::StatusCode;

use super::dto::{
    GateError, LinkedIssue, ProposalCommit, ProposalCutIssue, ProposalDetail, ProposalGroup,
    ProposalPage, ProposalRepo, ProposalRevisionView, ProposalSummary,
};
use super::indexer;
use super::indexer::Actor;
use super::links;
use super::merge;
use super::rows;
use super::rows::Row;
use super::stack;
use super::stack::{
    ChecksGate, ChecksStatus, ComplexityGate, CutProblem, DependencyGate, GroupStatus,
    MAX_STACK_COMMITS, MergeGates, Partition, Stack, StackCommit,
};
use super::threads::timed_out;
use crate::AppState;
use crate::server::access;
use crate::server::auth;
use crate::server::ci;
use crate::server::ci_runners;
use crate::server::db::next_work_item_scoped_id;
use crate::server::entities::{
    issue, project, proposal, proposal_approval, proposal_event, proposal_issue,
    proposal_merge_group, proposal_revision, user, work_item,
};
use crate::server::enums::{
    ProjectRole, ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState,
    WorkItemKind,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::graph::{CommitGraph, NodeIndex};
use crate::server::num::saturating_i64;
use crate::server::project::SERVER_CLIENT;
use crate::server::project::{Overlay, Project};
use crate::server::projects;
use crate::server::projects::{MergeRules, can_maintain};
use crate::server::push;
use crate::server::push::{Authority, Checked, Proof, PushContext};
use crate::server::reads;
use crate::server::repo::snapshot::Snapshot;
use crate::server::signing::{CommitSignature, KeyRing};
use crate::server::storage::ProjectPath;
use crate::server::subprojects;
use crate::server::typeid::{
    IssueId, ProjectId, ProposalId, ProposalMergeGroupId, UserId, WorkItemId,
};
use crate::server::work_item_search::{SearchSnippet, ranked_ids};
use tokio::sync::OwnedMutexGuard;

/// Most proposals a list returns per page, and its default page size.
pub const MAX_LIST_LIMIT: u64 = 100;
const DEFAULT_LIST_LIMIT: u64 = 50;
/// Longest title. The web forms (`rpc.rs`) have the same limits.
pub const MAX_TITLE_CHARS: usize = 200;
/// Longest description.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Attempts to allocate a scoped number before a create gives up.
const CREATE_ATTEMPTS: usize = 5;

/// The body of `POST …/proposals`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProposal {
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Defaults to the project's default bookmark.
    pub to_bookmark: Option<String>,
    #[serde(default)]
    pub draft: bool,
    /// Change IDs (reverse hex) of the cut points.
    #[serde(default)]
    pub cuts: Vec<String>,
    /// Numbers of issues the proposal closes: those of the project, or of a subproject's parent.
    #[serde(default)]
    pub closes: Vec<i64>,
    pub source: ProposalSource,
}

/// Where a new proposal's changes come from.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposalSource {
    /// A bookmark on the server.
    Bookmark(String),
    /// An anonymous proposal's head and the uploaded packs that hold its new commits.
    Anonymous(AnonymousSource),
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnonymousSource {
    pub head_commit_id: String,
    #[serde(default)]
    pub packs: Vec<String>,
}

/// The body of `PATCH …/proposals/{n}`. `state` takes `draft`, `open` (also reopening a
/// closed proposal), or `closed`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalPatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub state: Option<ProposalState>,
    /// The full set of issue numbers the proposal closes, replacing its current links; `None`
    /// leaves them alone.
    pub closes: Option<Vec<i64>>,
    /// What the web's form showed when it was opened: only what its user changed is applied.
    #[serde(skip)]
    pub opened: Option<OpenedProposal>,
    /// Opens a closed proposal in the state it had before ([`reopen`]), whatever `state` says.
    #[serde(skip)]
    pub reopen: bool,
}

/// The values that a form edits, as they were when it was opened.
#[derive(Clone, Debug, Default)]
pub struct OpenedProposal {
    pub title: String,
    pub body: String,
    pub closes: Vec<i64>,
}

/// The query of a proposal list.
#[derive(Clone, Debug, Default)]
pub struct ProposalFilter {
    /// One repository of the project and its subprojects; `None` for all of them.
    pub repo: Option<ProposalRepo>,
    pub state: Option<ProposalState>,
    /// The proposal's source ref (the bookmark it proposes).
    pub source_ref: Option<String>,
    pub author: Option<String>,
    pub search: Option<String>,
    pub sort: ProposalSort,
    pub ready_only: bool,
    pub offset: u64,
    /// At most [`MAX_LIST_LIMIT`]; defaults to 50.
    pub limit: Option<u64>,
}

/// The order of a proposal list.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProposalSort {
    #[default]
    Relevance,
    Recent,
    Oldest,
}

/// A project as both stores know it.
pub(super) struct Target {
    pub(super) row: project::Model,
    pub(super) project: Arc<Project>,
}

pub(super) async fn target(state: &AppState, path: &ProjectPath) -> ApiResult<Target> {
    let row = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::project_not_found(path))?;
    let project = state.registry.get(path).await?;
    if row.id != rows::project_id(&project) {
        return Err(replaced(path));
    }
    project.refresh().await?;
    Ok(Target { row, project })
}

/// The project at `path` with its [`indexer::lock`], which is held while the guard lives. Waiting
/// for it can take as long as a merge, so everything is read after it, such as the merge rules.
pub(super) async fn locked(
    state: &AppState,
    path: &ProjectPath,
) -> ApiResult<(Target, OwnedMutexGuard<()>)> {
    let id = target(state, path).await?.row.id;
    let guard = indexer::lock(&id).await;
    let target = target(state, path).await?;
    if target.row.id != id {
        return Err(replaced(path));
    }
    Ok((target, guard))
}

/// Another project took the place of the one at `path`.
pub(super) fn replaced(path: &ProjectPath) -> ApiError {
    ApiError::conflict(
        "stale_state",
        format!("project {path} changed while it was read; try again"),
    )
}

pub(super) async fn find(state: &AppState, target: &Target, number: i32) -> ApiResult<Row> {
    match rows::by_number(&state.db, &target.row.id, number).await? {
        Some(row) => Ok(row),
        None => {
            let elsewhere = subprojects::locate(&state.db, &target.row, number).await?;
            Err(not_found(&target.row.path, number, elsewhere.as_ref()))
        }
    }
}

/// The `404` of a proposal `#number` that the project at `path` doesn't have. It names the project
/// of the same family that does have it, `elsewhere`, which the same users can read.
pub(super) fn not_found(path: &str, number: i32, elsewhere: Option<&project::Model>) -> ApiError {
    let message = match elsewhere {
        Some(other) => format!("proposal #{number} is in {}, not in {path}", other.path),
        None => format!("proposal #{number} not found in {path}"),
    };
    ApiError::not_found("proposal_not_found", message)
}

/// Whether `caller` may edit the proposal: its author, or a maintainer of the project.
pub(super) async fn can_edit(
    state: &AppState,
    project_id: &ProjectId,
    row: &Row,
    caller: &user::Model,
) -> ApiResult<bool> {
    Ok(row.proposal.author_id == caller.id || can_maintain(&state.db, project_id, caller).await?)
}

/// Fails unless `caller` is the proposal's author or maintains the project.
pub(super) async fn authorize(
    state: &AppState,
    target: &Target,
    row: &Row,
    caller: &user::Model,
) -> ApiResult<()> {
    if can_edit(state, &target.row.id, row, caller).await? {
        return Ok(());
    }
    Err(not_allowed(format!(
        "only the author or a maintainer may change proposal #{}",
        row.number
    )))
}

/// The `403` of a proposal write the caller may not make.
pub(super) fn not_allowed(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "not_allowed", message)
}

/// Fails for a merged proposal, and with `active` also for a closed one.
pub(super) fn ensure_mutable(row: &Row, active: bool) -> ApiResult<()> {
    match row.proposal.state {
        ProposalState::Merged => Err(ApiError::conflict(
            "proposal_merged",
            format!("proposal #{} is merged and cannot change", row.number),
        )),
        ProposalState::Closed if active => Err(ApiError::conflict(
            "proposal_closed",
            format!("proposal #{} is closed; reopen it first", row.number),
        )),
        _ => Ok(()),
    }
}

/// The write path of proposal `#number`: the project, its [`indexer::lock`] (held while the
/// guard lives) with leftover merge intents settled ([`merge::recover`]), and the proposal,
/// which `caller` may edit and which is not merged (with `active`, nor closed).
pub(super) async fn lock_writable(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    active: bool,
) -> ApiResult<(Target, OwnedMutexGuard<()>, Row)> {
    let (target, guard) = locked(state, path).await?;
    let caller = &auth::active_user(state, &caller.id).await?;
    merge::recover(state, &target.project, &target.row.id).await?;
    let row = find(state, &target, number).await?;
    authorize(state, &target, &row, caller).await?;
    ensure_mutable(&row, active)?;
    Ok((target, guard, row))
}

fn title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(ApiError::bad_request(
            "bad_title",
            "a proposal needs a title",
        ));
    }
    if title.contains(breaks_line) {
        return Err(ApiError::bad_request(
            "bad_title",
            "a title can't contain line breaks, tabs, or other control characters",
        ));
    }
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(ApiError::bad_request(
            "bad_title",
            format!("a title has at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    Ok(title.to_owned())
}

/// The description of a proposal, at most [`MAX_BODY_BYTES`] long.
fn description(body: String) -> ApiResult<String> {
    if body.len() > MAX_BODY_BYTES {
        return Err(ApiError::bad_request(
            "bad_body",
            format!("a description has at most {MAX_BODY_BYTES} bytes"),
        ));
    }
    Ok(body)
}

/// A full change ID in jj's reverse hex.
fn change_id(text: &str) -> ApiResult<ChangeId> {
    rows::change_id(text).ok_or_else(|| {
        ApiError::bad_request(
            "bad_cut",
            format!("{text:?} is not a full change ID in reverse hex"),
        )
    })
}

fn bad_cut(change: &ChangeId, problem: CutProblem) -> ApiError {
    let why = match problem {
        CutProblem::NotInStack => "it is not in the proposal's stack",
        CutProblem::Divergent => "more than one commit of the stack has it",
        CutProblem::Head => "it is the stack's head, which ends the last group",
        CutProblem::NotChokePoint => "a parallel branch or a merge passes it",
        CutProblem::Duplicate => "it is already a cut point",
    };
    ApiError::bad_request(
        "bad_cut",
        format!("{} cannot be a cut point: {why}", change.reverse_hex()),
    )
}

/// The single commit of a bookmark in `view`.
pub(crate) fn bookmark_head<'a>(view: &'a pb::View, name: &str) -> ApiResult<&'a Bytes> {
    let target = rows::view_target(view, pb::RefKind::Bookmark, name).ok_or_else(|| {
        ApiError::not_found("bookmark_not_found", format!("bookmark {name} not found"))
    })?;
    target.as_normal().ok_or_else(|| {
        ApiError::conflict(
            "bookmark_conflicted",
            format!("bookmark {name} is conflicted"),
        )
    })
}

/// Rejects a self-proposal or a source that is already proposed.
pub(super) async fn check_bookmark_source(
    state: &AppState,
    target: &Target,
    bookmark: &str,
    to_bookmark: &str,
) -> ApiResult<()> {
    if bookmark == to_bookmark {
        return Err(ApiError::bad_request(
            "bad_source",
            format!("bookmark {bookmark} cannot propose changes to itself"),
        ));
    }
    if let Some(existing) = rows::active(&state.db, &target.row.id)
        .await?
        .into_iter()
        .find(|row| row.proposes_bookmark(bookmark))
    {
        return Err(ApiError::conflict(
            "proposal_exists",
            format!("proposal #{} already proposes {bookmark}", existing.number),
        ));
    }
    Ok(())
}

/// The error of a write that needs what `error` names as missing.
pub(super) fn gate_error(error: GateError, row: &Row) -> ApiError {
    let proposal = &row.proposal;
    match error {
        GateError::TargetMissing => ApiError::conflict(
            "target_missing",
            format!(
                "target bookmark {} is missing or conflicted",
                proposal.to_bookmark
            ),
        ),
        GateError::SourceMissing => ApiError::conflict(
            "source_missing",
            format!("source {} is missing or conflicted", proposal.source_ref),
        ),
        GateError::StackUnavailable => ApiError::conflict(
            "stack_unavailable",
            format!("the stack of proposal #{} cannot be read", row.number),
        ),
    }
}

/// Whether a database error is a unique constraint violation (a scoped number taken
/// concurrently).
fn is_unique_violation(err: &DbErr) -> bool {
    matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)))
}

/// A server change of the proposal ref `name`.
fn proposal_update(
    name: &str,
    expected: Option<pb::RefTarget>,
    new_target: Option<Bytes>,
) -> (pb::RefKind, pb::RefUpdate) {
    (
        pb::RefKind::Proposal,
        pb::RefUpdate {
            name: name.to_owned(),
            expected,
            new_target: new_target.map(pb::RefTarget::normal),
            force: false,
        },
    )
}

/// Publishes `updates` and `pins` with [`Authority::Server`] and moves the `projects` row
/// forward; gives the new operation's sequence number (the current one when nothing had to be
/// written). A rejection is `409 stale_state`.
pub(crate) async fn publish_server(
    state: &AppState,
    project: &Project,
    updates: Vec<(pb::RefKind, pb::RefUpdate)>,
    pins: Vec<Bytes>,
    packs: Vec<String>,
    description: String,
) -> ApiResult<u64> {
    let proof = Proof::Own;
    publish_proven(state, project, updates, pins, packs, description, proof).await
}

/// [`publish_server`] of packs that `proof` is for.
async fn publish_proven(
    state: &AppState,
    project: &Project,
    updates: Vec<(pb::RefKind, pb::RefUpdate)>,
    pins: Vec<Bytes>,
    packs: Vec<String>,
    description: String,
    proof: Proof<'_>,
) -> ApiResult<u64> {
    let context = PushContext::default();
    let response = push::publish_with(
        project,
        push::Publish {
            packs,
            pack: Bytes::new(),
            updates,
            pins,
            description,
            client: SERVER_CLIENT.to_owned(),
            context: &context,
            authority: Authority::Server,
        },
        proof,
    )
    .await?;
    if !response.accepted {
        return Err(rejection(&response));
    }
    advance_projects_row(state, project).await;
    Ok(response.op_seq)
}

/// The `409 stale_state` of a server publish that was not accepted.
pub(super) fn rejection(response: &pb::PushResponse) -> ApiError {
    let reasons: Vec<&str> = response
        .results
        .iter()
        .map(|result| result.message.as_str())
        .filter(|message| !message.is_empty())
        .collect();
    ApiError::conflict(
        "stale_state",
        format!("{}: {}", response.message, reasons.join("; ")),
    )
}

/// Moves the `projects` row of `project` forward to its current operation; a failure is
/// logged, since the operation is already published.
pub(super) async fn advance_projects_row(state: &AppState, project: &Project) {
    let op = project.current_op();
    if let Some(row) = projects::from_info(&project.info(), op.timestamp_millis)
        && let Err(err) = projects::advance(state, row).await
    {
        tracing::warn!(project = %project.key, "the projects table missed an update: {err}");
    }
}

/// Publishes `update` of a proposal ref with `pins` and `packs` ([`publish_server`]). A failed
/// publish may still have written its operation: when the ref is where `update` puts it
/// anyway, that operation is the result ([`published_anyway`]).
async fn publish_ref(
    state: &AppState,
    project: &Project,
    update: (pb::RefKind, pb::RefUpdate),
    pins: Vec<Bytes>,
    packs: Vec<String>,
    description: String,
    proof: Proof<'_>,
) -> ApiResult<u64> {
    let name = update.1.name.clone();
    let head = update
        .1
        .new_target
        .as_ref()
        .and_then(pb::RefTarget::as_normal)
        .cloned();
    match publish_proven(
        state,
        project,
        vec![update],
        pins,
        packs,
        description,
        proof,
    )
    .await
    {
        Ok(seq) => Ok(seq),
        Err(err) => published_anyway(project, &name, head.as_ref())
            .await
            .ok_or(err),
    }
}

/// After a failed publish of the proposal ref `name`: the current operation, if the ref is at
/// `head` (`None`: absent) anyway, since a publish can fail after its operation was written.
async fn published_anyway(project: &Project, name: &str, head: Option<&Bytes>) -> Option<u64> {
    project.refresh().await.ok()?;
    let current = project.current_op();
    let view = current.view.clone().unwrap_or_default();
    let actual = rows::view_target(&view, pb::RefKind::Proposal, name);
    let at = match (actual, head) {
        (None, None) => true,
        (Some(actual), Some(head)) => actual.as_normal() == Some(head),
        _ => false,
    };
    at.then_some(current.seq)
}

/// The commits among the hex IDs `ids` that the project has, once each, as pins.
fn known_commits<'a>(project: &Project, ids: impl IntoIterator<Item = &'a str>) -> Vec<Bytes> {
    let mut pins: Vec<Bytes> = Vec::new();
    for id in ids {
        let Ok(bytes) = hex::decode(id) else {
            continue;
        };
        let bytes = Bytes::from(bytes);
        if !pins.contains(&bytes) && project.with_graph(|graph| graph.contains(&bytes)) {
            pins.push(bytes);
        }
    }
    pins
}

/// Pins the head and base of the latest revision of proposal `#number` with a pins-only
/// operation (none when they are pinned already), so its recorded history survives prune (D4)
/// even when a push raced the write that recorded it. A failure is logged.
pub(super) async fn pin_latest(
    state: &AppState,
    project: &Project,
    proposal_id: &ProposalId,
    number: i32,
) {
    let latest = match rows::latest_revision(&state.db, proposal_id).await {
        Ok(Some(latest)) => latest,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(project = %project.key, number, "cannot pin a proposal: {err}");
            return;
        }
    };
    let pins = known_commits(
        project,
        [
            latest.head_commit_id.as_str(),
            latest.base_commit_id.as_str(),
        ],
    );
    if pins.is_empty() {
        return;
    }
    let description = format!("pin proposal #{number}");
    if let Err(err) =
        publish_server(state, project, Vec::new(), pins, Vec::new(), description).await
    {
        tracing::warn!(project = %project.key, number, "cannot pin a proposal: {err}");
    }
}

/// Runs the indexer after a write, under the caller's [`indexer::lock`]; a failure is logged and
/// tried again later ([`indexer::retry`]), since the write already happened.
pub(super) async fn index(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    actor: Option<&Actor>,
) {
    if let Err(err) = indexer::index_locked(state, project, project_id, actor).await {
        tracing::warn!(project = %project.key, "proposal indexing failed: {err}");
        indexer::retry(state, project_id, actor);
    }
}

/// A snapshot of the current operation and that operation's view, so the view names only
/// commits the snapshot knows.
pub(crate) async fn snapshot_view(
    state: &AppState,
    project: &Project,
) -> ApiResult<(Snapshot, pb::View)> {
    let snapshot = state.registry.snapshot(&project.key).await?;
    let seq = snapshot.op_seq();
    let current = project.current_op();
    let op = if current.seq == seq {
        current
    } else {
        Arc::new(project.read_op(seq).await?.ok_or_else(|| {
            ApiError::internal(format!("operation {seq} of {} disappeared", project.key))
        })?)
    };
    Ok((snapshot, op.view.clone().unwrap_or_default()))
}

/// What `head` reaches through the uploaded packs in `overlay`: the published commits where that
/// ends, and the new ones, parents first. Refuses packs with other new commits: nothing would show
/// those, or limit them.
fn uploaded_commits(
    graph: &CommitGraph,
    overlay: &Overlay,
    head: &Bytes,
) -> ApiResult<(Vec<NodeIndex>, Vec<(Bytes, Arc<pb::Commit>)>)> {
    let unknown = |id: &Bytes| {
        ApiError::bad_request(
            "unknown_commit",
            format!(
                "commit {} is not on the server and not in the uploaded packs",
                hex::encode(id)
            ),
        )
    };
    // Depth first through the new commits, each emitted after its parents.
    let mut frontier = Vec::new();
    let mut new: Vec<(Bytes, Arc<pb::Commit>)> = Vec::new();
    let mut seen: HashSet<Bytes> = HashSet::new();
    let mut todo = vec![(head.clone(), false)];
    while let Some((id, expanded)) = todo.pop() {
        if expanded {
            let commit = overlay.commits[&id].clone();
            new.push((id, commit));
            continue;
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        if let Some(node) = graph.lookup(&id) {
            frontier.push(node);
            continue;
        }
        let commit = overlay.commits.get(&id).ok_or_else(|| unknown(&id))?;
        if seen.len() > MAX_STACK_COMMITS + 1 {
            return Err(stack::stack_too_large());
        }
        todo.push((id.clone(), true));
        for parent in commit.parents.iter().rev() {
            todo.push((parent.clone(), false));
        }
    }
    let uploaded = overlay
        .commits
        .keys()
        .filter(|id| !graph.contains(id))
        .count();
    if uploaded > new.len() {
        return Err(ApiError::bad_request(
            "unrelated_commits",
            format!(
                "the packs have {} commits that are not in the proposal",
                uploaded - new.len()
            ),
        ));
    }
    Ok((frontier, new))
}

/// Checks the packs of a proposal from an uploaded head, before the locks: that takes as long as
/// for a push.
async fn check_source(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    source: &ProposalSource,
) -> ApiResult<Option<Checked>> {
    let ProposalSource::Anonymous(source) = source else {
        return Ok(None);
    };
    if source.packs.is_empty() {
        return Ok(None);
    }
    access::check(state, Some(&caller.id), path).await?;
    let project = target(state, path).await?.project;
    let head = head_id(&project, &source.head_commit_id)?;
    let overlay = project.load_overlay(&source.packs).await?;
    push::check_commits(&project, &overlay).await?;
    project.with_graph(|graph| uploaded_commits(graph, &overlay, &head))?;
    drop(overlay);
    let checked = push::check(&project, &source.packs, &caller.id).await?;
    push::require(&project, &source.packs, checked.as_ref()).await?;
    Ok(checked)
}

/// The commit ID `hex` of a proposal's uploaded head.
fn head_id(project: &Project, head: &str) -> ApiResult<Bytes> {
    hex::decode(head)
        .ok()
        .filter(|bytes| bytes.len() == project.id_len())
        .map(Bytes::from)
        .ok_or_else(|| {
            ApiError::bad_request("bad_commit_id", format!("{head:?} is not a full commit ID"))
        })
}

/// The stack of an anonymous proposal whose `head` may be in the uploaded `packs`, before they
/// are published: the new commits reachable from `head` through the packs, after the commits of
/// the server that they reach and `base` does not.
async fn overlay_stack(
    project: &Project,
    packs: &[String],
    base: &Bytes,
    head: &Bytes,
) -> ApiResult<Stack> {
    let overlay = project.load_overlay(packs).await?;
    push::check_commits(project, &overlay).await?;
    let mut commits = project.with_graph(|graph| {
        let base_node = graph.lookup(base).ok_or_else(|| {
            ApiError::internal(format!(
                "bookmark target {} is not in the graph",
                hex::encode(base)
            ))
        })?;
        let (frontier, new) = uploaded_commits(graph, &overlay, head)?;
        let server = graph.missing(&frontier, &[base_node]);
        stack::check_walk(server.len())?;
        let to_stack = |id: &Bytes, commit: &pb::Commit| StackCommit {
            commit_id: CommitId::new(id.to_vec()),
            change_id: ChangeId::new(commit.change_id.to_vec()),
            parents: commit
                .parents
                .iter()
                .map(|parent| CommitId::new(parent.to_vec()))
                .collect(),
            conflicted: commit.root_tree.len() > 1,
            signed: commit.signed,
            // Commits of uploaded packs are not in jj's store yet; nothing gates on these.
            secure_sig: None,
            signature: CommitSignature::Unverified,
        };
        let mut commits = Vec::with_capacity(server.len() + new.len());
        for node in server {
            let id = graph.id(node);
            let commit = graph
                .commit(id)
                .ok_or_else(|| ApiError::internal("a graph node has no commit"))?;
            commits.push(to_stack(id, commit));
        }
        commits.extend(new.iter().map(|(id, commit)| to_stack(id, commit)));
        ApiResult::Ok(commits)
    })?;
    let ids: Vec<CommitId> = (commits.iter())
        .map(|commit| commit.commit_id.clone())
        .collect();
    let base = CommitId::new(base.to_vec());
    let landed = stack::landed(project, &base, &ids).await?;
    let kept: HashSet<CommitId> = stack::unlanded(ids, &landed)?.into_iter().collect();
    commits.retain(|commit| kept.contains(&commit.commit_id));
    Ok(Stack::new(base, CommitId::new(head.to_vec()), commits).with_landed(landed))
}

/// The issue IDs of the issue numbers `closes`; an unknown number is `400 issue_not_found`. A
/// subproject has no issues of its own, so there they are its parent's.
async fn issue_ids(state: &AppState, target: &Target, closes: &[i64]) -> ApiResult<Vec<IssueId>> {
    let numbers: BTreeSet<i64> = closes.iter().copied().collect();
    let mut ids = Vec::with_capacity(numbers.len());
    for number in numbers {
        let not_found =
            || ApiError::bad_request("issue_not_found", format!("issue #{number} not found"));
        let scoped = i32::try_from(number).map_err(|_| not_found())?;
        let issue = issue::Entity::find()
            .inner_join(work_item::Entity)
            .filter(work_item::Column::ProjectId.eq(projects::governing_id(&target.row).clone()))
            .filter(work_item::Column::ScopedId.eq(scoped))
            .filter(work_item::Column::Kind.eq(WorkItemKind::Issue))
            .one(&state.db)
            .await?
            .ok_or_else(not_found)?;
        ids.push(issue.id);
    }
    Ok(ids)
}

/// Creates a proposal by `caller` in the project at `path` (see the module documentation).
pub async fn create(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    input: CreateProposal,
) -> ApiResult<ProposalDetail> {
    let named =
        matches!(&input.source, ProposalSource::Anonymous(source) if !source.packs.is_empty());
    let _permit = match named {
        true => Some(
            state
                .registry
                .caches()
                .work
                .admit_upload(&caller.id)
                .await?,
        ),
        false => None,
    };
    for _ in 0..CREATE_ATTEMPTS {
        let checked = check_source(state, caller, path, &input.source).await?;
        let created = {
            let (state, caller, path) = (state.clone(), caller.clone(), path.clone());
            let input = input.clone();
            merge::uninterrupted(async move {
                // Under the lock, the one-proposal-per-bookmark check, the number, and the first
                // revision cannot interleave with another create, a close, or the indexer.
                let (target, _guard) = locked(&state, &path).await?;
                if let Some(checked) = &checked
                    && !checked.holds(&target.project)
                {
                    return Ok(None);
                }
                let caller = auth::active_user(&state, &caller.id).await?;
                let proof = Proof::Checked(checked.as_ref());
                let created = create_locked(&state, &caller, &target, input, proof).await;
                created.map(Some)
            })
            .await?
        };
        if let Some(number) = created {
            return detail(state, caller, path, number).await;
        }
    }
    Err(replaced(path))
}

/// [`create`] for a caller that holds the [`indexer::lock`] of `target`, with packs that `proof` is
/// for; gives the number of the
/// proposal. An error means that there is none, unless its rows couldn't be deleted either; then
/// the next run of the indexer deletes them.
pub(super) async fn create_locked(
    state: &AppState,
    caller: &user::Model,
    target: &Target,
    input: CreateProposal,
    proof: Proof<'_>,
) -> ApiResult<i32> {
    let name = title(&input.title)?;
    let body = description(input.body)?;
    let project = &target.project;
    project.refresh().await?;
    let view = project.current_view();
    let to_bookmark = input
        .to_bookmark
        .clone()
        .unwrap_or_else(|| target.row.default_bookmark.clone());
    let base = bookmark_head(&view, &to_bookmark)?.clone();
    let cuts = input
        .cuts
        .iter()
        .map(|cut| change_id(cut))
        .collect::<ApiResult<Vec<_>>>()?;
    let issues = issue_ids(state, target, &input.closes).await?;
    let (source_kind, bookmark, stack, packs) = match &input.source {
        ProposalSource::Bookmark(bookmark) => {
            check_bookmark_source(state, target, bookmark, &to_bookmark).await?;
            let head = bookmark_head(&view, bookmark)?;
            let snapshot = state.registry.snapshot(&project.key).await?;
            let stack = stack::load(
                &snapshot,
                &CommitId::new(base.to_vec()),
                &CommitId::new(head.to_vec()),
            )
            .await?;
            (
                ProposalSourceKind::Bookmark,
                Some(bookmark.clone()),
                stack,
                Vec::new(),
            )
        }
        ProposalSource::Anonymous(source) => {
            let head = head_id(project, &source.head_commit_id)?;
            let stack = overlay_stack(project, &source.packs, &base, &head).await?;
            (
                ProposalSourceKind::Anonymous,
                None,
                stack,
                source.packs.clone(),
            )
        }
    };
    if stack.is_empty() || stack.is_landed() {
        return Err(ApiError::bad_request(
            "empty_proposal",
            format!("the changes are already in {to_bookmark}"),
        ));
    }
    if let Some(issue) = stack.partition(&cuts).issues.first() {
        return Err(bad_cut(&issue.change_id, issue.problem));
    }

    let (proposal, number) = insert(
        state,
        caller,
        target,
        &view,
        NewRows {
            name,
            body,
            draft: input.draft,
            source_kind,
            bookmark,
            to_bookmark,
            cuts,
            issues,
        },
    )
    .await?;
    let seq = if source_kind == ProposalSourceKind::Anonymous {
        let head = Bytes::copy_from_slice(stack.head().as_bytes());
        let update = proposal_update(&proposal.source_ref, None, Some(head));
        let description = format!("open proposal #{number}");
        match publish_ref(
            state,
            project,
            update,
            Vec::new(),
            packs,
            description,
            proof,
        )
        .await
        {
            Ok(seq) => seq,
            Err(err) => {
                rows::delete(&state.db, &proposal).await?;
                return Err(err);
            }
        }
    } else {
        project.current_op().seq
    };
    tracing::info!(project = %project.key, number, user = %caller.id, "opened proposal");
    let actor = Actor {
        op_seq: seq,
        user: caller.id.clone(),
    };
    index(state, project, &target.row.id, Some(&actor)).await;
    pin_latest(state, project, &proposal.id, number).await;
    Ok(number)
}

/// The rows of a new proposal.
struct NewRows {
    name: String,
    body: String,
    draft: bool,
    source_kind: ProposalSourceKind,
    /// The source bookmark; `None` for an anonymous proposal, whose source is `pr-N`.
    bookmark: Option<String>,
    to_bookmark: String,
    cuts: Vec<ChangeId>,
    issues: Vec<IssueId>,
}

/// Inserts the rows of a new proposal in one transaction with the next scoped number, retrying
/// when another create took it; gives the proposal and its number. A number whose `pr-N` is in
/// `view` (an orphan of a failed create) is skipped, so a new proposal never inherits its ref.
async fn insert(
    state: &AppState,
    caller: &user::Model,
    target: &Target,
    view: &pb::View,
    rows: NewRows,
) -> ApiResult<(proposal::Model, i32)> {
    for attempt in 1..=CREATE_ATTEMPTS {
        let result: Result<(proposal::Model, i32), DbErr> = async {
            let now = Utc::now();
            let txn = projects::write_txn(state).await?;
            let mut number = next_work_item_scoped_id(&txn, &target.row.id).await?;
            while super::rows::view_target(
                view,
                pb::RefKind::Proposal,
                &proposal_ref_name(u64::try_from(number).unwrap_or_default()),
            )
            .is_some()
            {
                number = next_work_item_scoped_id(&txn, &target.row.id).await?;
            }
            let work_item_id = WorkItemId::new();
            work_item::ActiveModel {
                id: Set(work_item_id.clone()),
                project_id: Set(target.row.id.clone()),
                scoped_id: Set(number),
                kind: Set(WorkItemKind::Proposal),
                created_at: Set(now),
            }
            .insert(&txn)
            .await?;
            let proposal_id = ProposalId::new();
            let source_ref = match &rows.bookmark {
                Some(bookmark) => bookmark.clone(),
                None => proposal_ref_name(u64::try_from(number).unwrap_or_default()),
            };
            let proposal = proposal::ActiveModel {
                id: Set(proposal_id.clone()),
                work_item_id: Set(work_item_id),
                author_id: Set(caller.id.clone()),
                name: Set(rows.name.clone()),
                body: Set(rows.body.clone()),
                state: Set(if rows.draft {
                    ProposalState::Draft
                } else {
                    ProposalState::Open
                }),
                source_kind: Set(rows.source_kind),
                source_ref: Set(source_ref),
                to_bookmark: Set(rows.to_bookmark.clone()),
                last_op_seq: Set(None),
                pending_merge: Set(None),
                merged_at: Set(None),
                closed_at: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
            }
            .insert(&txn)
            .await?;
            for boundary in rows
                .cuts
                .iter()
                .map(|cut| Some(cut.reverse_hex()))
                .chain([None])
            {
                group_row(&proposal_id, boundary, now).insert(&txn).await?;
            }
            rows::link_issues(&txn, &proposal_id, &rows.issues, now).await?;
            txn.commit().await?;
            Ok((proposal, number))
        }
        .await;
        match result {
            Ok(created) => return Ok(created),
            Err(err) if is_unique_violation(&err) && attempt < CREATE_ATTEMPTS => {
                tracing::info!(project = target.row.path, "scoped number taken; retrying");
            }
            Err(err) => return Err(err.into()),
        }
    }
    unreachable!("the last attempt returns")
}

/// A new unmerged group row ending at `boundary` (`None`: the tail group).
fn group_row(
    proposal_id: &ProposalId,
    boundary: Option<String>,
    now: chrono::DateTime<Utc>,
) -> proposal_merge_group::ActiveModel {
    proposal_merge_group::ActiveModel {
        id: Set(ProposalMergeGroupId::new()),
        proposal_id: Set(proposal_id.clone()),
        title: Set(None),
        state: Set(ProposalGroupState::Open),
        boundary_change_id: Set(boundary),
        merge_order: Set(None),
        merge_strategy: Set(None),
        merged_by_id: Set(None),
        merged_op_seq: Set(None),
        merged_base_commit_id: Set(None),
        merged_head_commit_id: Set(None),
        merged_change_ids: Set(None),
        merged_at: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

/// Edits the title, body, or state of proposal `#number` (see the module documentation).
pub async fn update(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    patch: ProposalPatch,
) -> ApiResult<ProposalDetail> {
    {
        let (state, caller, path) = (state.clone(), caller.clone(), path.clone());
        merge::uninterrupted(
            async move { write_update(&state, &caller, &path, number, patch).await },
        )
        .await?;
    }
    detail(state, caller, path, number).await
}

/// Opens the closed proposal `#number` again, as the draft it was if it was one. One that is open
/// again already stays as it is.
pub async fn reopen(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let patch = ProposalPatch {
        reopen: true,
        ..ProposalPatch::default()
    };
    update(state, caller, path, number, patch).await
}

/// The state that a closed proposal had before.
async fn state_before_close(
    state: &AppState,
    proposal_id: &ProposalId,
) -> ApiResult<ProposalState> {
    let closed = proposal_event::Entity::find()
        .filter(proposal_event::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_event::Column::Kind.eq(ProposalEventKind::StateChanged))
        .order_by_desc(proposal_event::Column::CreatedAt)
        .order_by_desc(proposal_event::Column::Id)
        .one(&state.db)
        .await?;
    let before = closed.and_then(|event| event.payload?["from"].as_str().map(str::to_owned));
    Ok(match before.as_deref() {
        Some(before) if before == ProposalState::Draft.as_str() => ProposalState::Draft,
        _ => ProposalState::Open,
    })
}

/// [`update`], which must not stop between the ref and the rows.
async fn write_update(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    mut patch: ProposalPatch,
) -> ApiResult<()> {
    {
        let (target, _guard, row) = lock_writable(state, caller, path, number, false).await?;
        if patch.reopen {
            if row.is_active() {
                return Ok(());
            }
            patch.state = Some(state_before_close(state, &row.proposal.id).await?);
        }
        if let Some(opened) = patch.opened.take() {
            keep_unchanged(state, &row, &opened, &mut patch).await?;
        }
        let closes = match &patch.closes {
            Some(numbers) => Some(issue_ids(state, &target, numbers).await?),
            None => None,
        };
        let proposal = &row.proposal;
        let now = Utc::now();
        let mut edit = proposal::ActiveModel {
            id: Unchanged(proposal.id.clone()),
            updated_at: Set(now),
            ..Default::default()
        };
        // An edit form sends the title back as it is, also one from before the rules of `title`.
        let new_title = patch.title.filter(|title| *title != proposal.name);
        if let Some(new_title) = &new_title {
            edit.name = Set(title(new_title)?);
        }
        if let Some(body) = patch.body.filter(|body| *body != proposal.body) {
            edit.body = Set(description(body)?);
        }
        let mut transition = None;
        let mut reopened = false;
        match patch.state {
            None => {}
            Some(to) if to == proposal.state => {}
            Some(ProposalState::Merged) => {
                return Err(ApiError::bad_request(
                    "bad_state",
                    "a proposal is merged by merging it, not by an edit",
                ));
            }
            Some(ProposalState::Closed) => {
                let seq = close_ref(state, &target, &row).await?;
                edit.state = Set(ProposalState::Closed);
                edit.closed_at = Set(Some(now));
                edit.last_op_seq = Set(Some(saturating_i64(seq)));
                transition = Some((proposal.state, ProposalState::Closed, Some(seq)));
            }
            Some(to) if proposal.state == ProposalState::Closed => {
                check_reopen(state, &target, &row).await?;
                edit.state = Set(to);
                edit.closed_at = Set(None);
                edit.last_op_seq = Set(None);
                reopened = true;
                // The row first: a crash before `pr-N` is back leaves an open anonymous
                // proposal without it, which the indexer closes again.
                edit.clone().update(&state.db).await?;
                let seq = match reopen_ref(state, &target, &row).await {
                    Ok(seq) => seq,
                    Err(err) => {
                        proposal::ActiveModel {
                            id: Unchanged(proposal.id.clone()),
                            name: Set(proposal.name.clone()),
                            body: Set(proposal.body.clone()),
                            state: Set(proposal.state),
                            closed_at: Set(proposal.closed_at),
                            last_op_seq: Set(proposal.last_op_seq),
                            updated_at: Set(proposal.updated_at),
                            ..Default::default()
                        }
                        .update(&state.db)
                        .await?;
                        return Err(err);
                    }
                };
                transition = Some((proposal.state, to, seq));
            }
            Some(to) => {
                edit.state = Set(to);
                transition = Some((proposal.state, to, None));
            }
        }
        let txn = projects::write_txn(state).await?;
        if !reopened {
            edit.update(&txn).await?;
        }
        if let Some(closes) = closes {
            rows::set_linked_issues(&txn, &proposal.id, &closes, now).await?;
        }
        if let Some((from, to, seq)) = transition {
            let payload = json!({ "from": from.as_str(), "to": to.as_str(), "op_seq": seq });
            rows::event(
                &txn,
                &proposal.id,
                Some(caller.id.clone()),
                ProposalEventKind::StateChanged,
                payload,
            )
            .await?;
        }
        txn.commit().await?;
        if transition.is_some() || new_title.is_some() {
            links::touch_linked(state, &proposal.id).await;
        }
        if reopened {
            index(state, &target.project, &target.row.id, None).await;
            pin_latest(state, &target.project, &proposal.id, number).await;
        }
    }
    Ok(())
}

/// Leaves out of `patch`, which a form sent that was `opened` with older values, what its user didn't
/// edit. What they did edit must still be as they saw it (`409 stale_state`).
async fn keep_unchanged(
    state: &AppState,
    row: &Row,
    opened: &OpenedProposal,
    patch: &mut ProposalPatch,
) -> ApiResult<()> {
    let proposal = &row.proposal;
    let moved = |what: &str| {
        ApiError::conflict(
            "stale_state",
            format!("someone else changed the {what}; copy your text and open the form again"),
        )
    };
    // The browser sends the line breaks of a form as CRLF.
    let same = |a: &str, b: &str| a.replace("\r\n", "\n") == b.replace("\r\n", "\n");
    if patch.title.as_ref() == Some(&opened.title) {
        patch.title = None;
    } else if patch.title.is_some() && proposal.name != opened.title {
        return Err(moved("title"));
    }
    if (patch.body.as_ref()).is_some_and(|body| same(body, &opened.body)) {
        patch.body = None;
    } else if patch.body.is_some() && !same(&proposal.body, &opened.body) {
        return Err(moved("description"));
    }
    let set = |numbers: &[i64]| numbers.iter().copied().collect::<BTreeSet<i64>>();
    let before = set(&opened.closes);
    if (patch.closes.as_ref()).is_some_and(|closes| set(closes) == before) {
        patch.closes = None;
    } else if patch.closes.is_some() {
        let id = &proposal.id;
        let linked = linked_issues(state, vec![id.clone()]).await?.remove(id);
        let now = linked.iter().flatten().map(|(number, _)| *number);
        if now.collect::<BTreeSet<i64>>() != before {
            return Err(moved("closed issues"));
        }
    }
    Ok(())
}

/// Pins the latest revision's head and base and the live ones (D4), deleting an anonymous
/// proposal's `pr-N` (if present) in the same operation; gives the operation that closes the
/// proposal (the current one when nothing had to be written).
async fn close_ref(state: &AppState, target: &Target, row: &Row) -> ApiResult<u64> {
    let project = &target.project;
    let proposal = &row.proposal;
    let view = project.current_view();
    let latest = rows::latest_revision(&state.db, &proposal.id).await?;
    let live = |kind, name: &str| {
        rows::view_target(&view, kind, name)
            .and_then(pb::RefTarget::as_normal)
            .map(|id| hex::encode(id))
    };
    let mut ids: Vec<String> = latest
        .iter()
        .flat_map(|latest| [latest.head_commit_id.clone(), latest.base_commit_id.clone()])
        .collect();
    ids.extend(live(rows::source_kind(proposal), &proposal.source_ref));
    ids.extend(live(pb::RefKind::Bookmark, &proposal.to_bookmark));
    let pins = known_commits(project, ids.iter().map(String::as_str));
    let description = format!("close proposal #{}", row.number);
    if proposal.source_kind == ProposalSourceKind::Anonymous
        && let Some(current) = rows::view_target(&view, pb::RefKind::Proposal, &proposal.source_ref)
    {
        let update = proposal_update(&proposal.source_ref, Some(current.clone()), None);
        return publish_ref(
            state,
            project,
            update,
            pins,
            Vec::new(),
            description,
            Proof::Own,
        )
        .await;
    }
    publish_server(state, project, Vec::new(), pins, Vec::new(), description).await
}

/// Checks that a closed proposal can reopen: a bookmark proposal needs its bookmark and no other
/// draft or open proposal from it, an anonymous one a revision to reopen at.
async fn check_reopen(state: &AppState, target: &Target, row: &Row) -> ApiResult<()> {
    let proposal = &row.proposal;
    if proposal.source_kind == ProposalSourceKind::Bookmark {
        bookmark_head(&target.project.current_view(), &proposal.source_ref)?;
        let active = rows::active(&state.db, &target.row.id).await?;
        if let Some(existing) = active
            .iter()
            .find(|other| other.proposes_bookmark(&proposal.source_ref))
        {
            return Err(ApiError::conflict(
                "proposal_exists",
                format!(
                    "proposal #{} already proposes {}",
                    existing.number, proposal.source_ref
                ),
            ));
        }
        return Ok(());
    }
    rows::latest_revision(&state.db, &proposal.id)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "stale_state",
                format!("proposal #{} has no revision to reopen at", row.number),
            )
        })?;
    Ok(())
}

/// Recreates an anonymous proposal's `pr-N` at the latest revision's head (pinned when it
/// closed); gives that operation, if one was written.
async fn reopen_ref(state: &AppState, target: &Target, row: &Row) -> ApiResult<Option<u64>> {
    let project = &target.project;
    let proposal = &row.proposal;
    if proposal.source_kind == ProposalSourceKind::Bookmark {
        return Ok(None);
    }
    let latest = rows::latest_revision(&state.db, &proposal.id)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "stale_state",
                format!("proposal #{} has no revision to reopen at", row.number),
            )
        })?;
    let head = Bytes::from(rows::commit_id(&latest.head_commit_id)?.as_bytes().to_vec());
    let view = project.current_view();
    let current = rows::view_target(&view, pb::RefKind::Proposal, &proposal.source_ref);
    if current.and_then(pb::RefTarget::as_normal) == Some(&head) {
        return Ok(None);
    }
    let update = proposal_update(&proposal.source_ref, current.cloned(), Some(head));
    let description = format!("reopen proposal #{}", row.number);
    publish_ref(
        state,
        project,
        update,
        Vec::new(),
        Vec::new(),
        description,
        Proof::Own,
    )
    .await
    .map(Some)
}

/// The current stack of a draft or open proposal, for cut edits.
async fn current_stack(state: &AppState, target: &Target, row: &Row) -> ApiResult<Stack> {
    let proposal = &row.proposal;
    let view = target.project.current_view();
    let base = rows::view_target(&view, pb::RefKind::Bookmark, &proposal.to_bookmark)
        .and_then(pb::RefTarget::as_normal)
        .ok_or_else(|| gate_error(GateError::TargetMissing, row))?;
    let head = rows::view_target(&view, rows::source_kind(proposal), &proposal.source_ref)
        .and_then(pb::RefTarget::as_normal)
        .ok_or_else(|| gate_error(GateError::SourceMissing, row))?;
    let snapshot = state.registry.snapshot(&target.project.key).await?;
    stack::load(
        &snapshot,
        &CommitId::new(base.to_vec()),
        &CommitId::new(head.to_vec()),
    )
    .await
}

/// Adds a cut point after `change`, or with `replaces` moves the cut point at `replaces` there.
/// Setting an existing cut again changes nothing.
pub async fn set_cut(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    change: &str,
    replaces: Option<&str>,
) -> ApiResult<ProposalDetail> {
    let change = change_id(change)?;
    let replaces = replaces.map(change_id).transpose()?;
    {
        let (target, _guard, row) = lock_writable(state, caller, path, number, true).await?;
        let proposal = &row.proposal;
        let groups = rows::groups(&state.db, &proposal.id).await?;
        let cut = |id: &ChangeId| {
            let hex = id.reverse_hex();
            rows::cut_rows(&groups).find(|group| group.boundary_change_id.as_deref() == Some(&hex))
        };
        let moved = replaces
            .as_ref()
            .map(|old| {
                cut(old).ok_or_else(|| {
                    ApiError::not_found(
                        "cut_not_found",
                        format!("{} is not a cut point of #{number}", old.reverse_hex()),
                    )
                })
            })
            .transpose()?;
        let unchanged = match &replaces {
            Some(old) => *old == change,
            None => cut(&change).is_some(),
        };
        if !unchanged {
            if cut(&change).is_some() {
                return Err(bad_cut(&change, CutProblem::Duplicate));
            }
            let stack = current_stack(state, &target, &row).await?;
            stack
                .cut_index(&change)
                .map_err(|problem| bad_cut(&change, problem))?;
            let mut cuts = rows::cut_ids(&groups);
            cuts.retain(|cut| Some(cut) != replaces.as_ref());
            cuts.push(change.clone());
            let drafts = rows::carried_drafts(&groups, &stack, &stack, &cuts);
            let now = Utc::now();
            let txn = projects::write_txn(state).await?;
            let (kind, payload) = match moved {
                Some(group) => {
                    proposal_merge_group::ActiveModel {
                        id: Unchanged(group.id.clone()),
                        boundary_change_id: Set(Some(change.reverse_hex())),
                        updated_at: Set(now),
                        ..Default::default()
                    }
                    .update(&txn)
                    .await?;
                    let payload = json!({
                        "from": group.boundary_change_id,
                        "to": change.reverse_hex(),
                    });
                    (ProposalEventKind::CutMoved, payload)
                }
                None => {
                    group_row(&proposal.id, Some(change.reverse_hex()), now)
                        .insert(&txn)
                        .await?;
                    (
                        ProposalEventKind::CutAdded,
                        json!({ "change_id": change.reverse_hex() }),
                    )
                }
            };
            rows::set_drafts(&txn, &proposal.id, &drafts, now).await?;
            rows::touch(&txn, &proposal.id, now).await?;
            rows::event(&txn, &proposal.id, Some(caller.id.clone()), kind, payload).await?;
            txn.commit().await?;
        }
    }
    detail(state, caller, path, number).await
}

/// Removes the cut point after `change`.
pub async fn remove_cut(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    change: &str,
) -> ApiResult<ProposalDetail> {
    let change = change_id(change)?;
    {
        let (target, _guard, row) = lock_writable(state, caller, path, number, true).await?;
        let proposal = &row.proposal;
        let groups = rows::groups(&state.db, &proposal.id).await?;
        let hex = change.reverse_hex();
        let group = rows::cut_rows(&groups)
            .find(|group| group.boundary_change_id.as_deref() == Some(&hex))
            .ok_or_else(|| {
                ApiError::not_found(
                    "cut_not_found",
                    format!("{hex} is not a cut point of #{number}"),
                )
            })?;
        // Only a draft needs the stack, to stay one.
        let drafts = if rows::drafts(&groups).is_empty() {
            Vec::new()
        } else {
            let stack = current_stack(state, &target, &row).await?;
            let mut cuts = rows::cut_ids(&groups);
            cuts.retain(|cut| *cut != change);
            rows::carried_drafts(&groups, &stack, &stack, &cuts)
        };
        let now = Utc::now();
        let txn = projects::write_txn(state).await?;
        proposal_merge_group::Entity::delete_by_id(group.id.clone())
            .exec(&txn)
            .await?;
        rows::set_drafts(&txn, &proposal.id, &drafts, now).await?;
        rows::touch(&txn, &proposal.id, now).await?;
        rows::event(
            &txn,
            &proposal.id,
            Some(caller.id.clone()),
            ProposalEventKind::CutRemoved,
            json!({ "change_id": hex }),
        )
        .await?;
        txn.commit().await?;
    }
    detail(state, caller, path, number).await
}

/// Changes the readiness of one unmerged group independently of the proposal.
pub async fn set_group_draft(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    group_id: &str,
    draft: bool,
) -> ApiResult<()> {
    let missing = || ApiError::not_found("group_not_found", "unmerged group not found");
    let id = group_id
        .parse::<ProposalMergeGroupId>()
        .map_err(|_| missing())?;
    let (_target, _guard, row) = lock_writable(state, caller, path, number, true).await?;
    let proposal_id = &row.proposal.id;
    let group = proposal_merge_group::Entity::find_by_id(id)
        .filter(proposal_merge_group::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_merge_group::Column::State.ne(ProposalGroupState::Merged))
        .one(&state.db)
        .await?
        .ok_or_else(missing)?;
    let readiness = if draft {
        ProposalGroupState::Draft
    } else {
        ProposalGroupState::Open
    };
    if group.state == readiness {
        return Ok(());
    }
    let txn = projects::write_txn(state).await?;
    let now = Utc::now();
    proposal_merge_group::ActiveModel {
        id: Unchanged(group.id),
        state: Set(readiness),
        updated_at: Set(now),
        ..Default::default()
    }
    .update(&txn)
    .await?;
    rows::touch(&txn, proposal_id, now).await?;
    rows::event(
        &txn,
        proposal_id,
        Some(caller.id.clone()),
        ProposalEventKind::GroupUpdated,
        json!({ "group_id": group_id, "state": readiness }),
    )
    .await?;
    Ok(txn.commit().await?)
}

/// A proposal's stack and gates as the current view sees them.
pub(super) struct Evaluation {
    pub(super) head: Option<String>,
    pub(super) base: Option<String>,
    pub(super) gate_error: Option<GateError>,
    pub(super) stack: Option<Stack>,
    pub(super) partition: Option<Partition>,
    /// Per unmerged group: who approves it (the author excluded).
    pub(super) approvals: Vec<Vec<UserId>>,
    /// Per unmerged group, for a draft or open proposal whose stack is readable.
    pub(super) gates: Vec<MergeGates>,
}

impl Evaluation {
    fn unmerged_groups(&self, row: &Row, groups: &[proposal_merge_group::Model]) -> usize {
        match &self.partition {
            Some(partition) => partition.groups.len(),
            None if row.proposal.state == ProposalState::Merged => 0,
            None => groups
                .iter()
                .filter(|group| group.state != ProposalGroupState::Merged)
                .count(),
        }
    }

    /// The next group to merge passes every gate.
    fn next_mergeable(&self) -> bool {
        self.gates.first().is_some_and(|gates| gates.mergeable)
    }
}

/// What evaluating proposals of a project for one caller reads once: the caller's role, the merge
/// rules, a snapshot with the view of its operation ([`snapshot_view`]), and the registered
/// signing keys.
pub(super) struct Inputs {
    /// Who the gates are for: they name only what this user, or a visitor (`None`), may read.
    pub(super) caller: Option<UserId>,
    pub(super) role: Option<ProjectRole>,
    pub(super) rules: MergeRules,
    /// A merge needs a passed check of each group's exact candidate, and the server runs checks.
    pub(super) checks: bool,
    pub(super) snapshot: Snapshot,
    pub(super) view: pb::View,
    pub(super) keys: KeyRing,
}

impl Inputs {
    pub(super) async fn load<'a>(
        state: &AppState,
        target: &Target,
        caller: impl Into<Option<&'a user::Model>>,
    ) -> ApiResult<Self> {
        let caller = caller.into();
        let role = match caller {
            Some(caller) => projects::role_of(&state.db, &target.row.id, caller).await?,
            None => None,
        };
        let rules = projects::merge_rules(&state.db, &target.row).await?;
        let (snapshot, view) = snapshot_view(state, &target.project).await?;
        let keys = KeyRing::load(&state.db).await?;
        let runner = rules.checks_pass
            && (state.ci.is_some()
                || ci_runners::checks_configured(&state.db, &target.row.id).await?);
        #[cfg(test)]
        let runner = runner || merge::hooks::CHECKS.lock().contains(&target.row.path);
        Ok(Self {
            caller: caller.map(|caller| caller.id.clone()),
            role,
            checks: rules.checks_pass && runner,
            rules,
            snapshot,
            view,
            keys,
        })
    }
}

/// A proposal with its latest revision, merge group rows, and [`Evaluation`].
pub(super) struct Loaded {
    pub(super) row: Row,
    pub(super) latest: Option<proposal_revision::Model>,
    pub(super) groups: Vec<proposal_merge_group::Model>,
    pub(super) evaluation: Evaluation,
}

/// Loads the rows of the proposal `row` of `target` and evaluates it with `inputs`.
pub(super) async fn load(
    state: &AppState,
    target: &Target,
    inputs: &Inputs,
    row: Row,
) -> ApiResult<Loaded> {
    let dependencies = links::dependency_gates(&state.db, inputs.caller.as_ref(), [&row.proposal])
        .await?
        .remove(&row.proposal.id)
        .unwrap_or_default();
    load_with(state, target, inputs, row, dependencies).await
}

/// [`load`] for a caller that read the gate of the proposal's `dependencies`
/// ([`links::dependency_gates`]), or that leaves out some that merge first.
pub(super) async fn load_with(
    state: &AppState,
    target: &Target,
    inputs: &Inputs,
    row: Row,
    dependencies: DependencyGate,
) -> ApiResult<Loaded> {
    let latest = rows::latest_revision(&state.db, &row.proposal.id).await?;
    let groups = rows::groups(&state.db, &row.proposal.id).await?;
    let evaluation = evaluate(
        state,
        inputs,
        &target.row,
        &row,
        latest.as_ref(),
        &groups,
        &dependencies,
    )
    .await?;
    Ok(Loaded {
        row,
        latest,
        groups,
        evaluation,
    })
}

/// The unmerged row of a partition group: its cut's row, or the tail row.
pub(super) fn row_of<'a>(
    groups: &'a [proposal_merge_group::Model],
    group: &stack::Group,
) -> Option<&'a proposal_merge_group::Model> {
    let boundary = group.boundary.as_ref().map(ChangeId::reverse_hex);
    groups
        .iter()
        .find(|row| row.state != ProposalGroupState::Merged && row.boundary_change_id == boundary)
}

/// The commits that each reviewer of a proposal approves, for [`stack::approvals`]: those whose
/// change they approved in their latest verdict on it ([`super::reviews::record_verdict`]).
async fn approved(
    state: &AppState,
    proposal_id: &ProposalId,
) -> ApiResult<BTreeMap<UserId, HashSet<CommitId>>> {
    let found = proposal_approval::Entity::find()
        .filter(proposal_approval::Column::ProposalId.eq(proposal_id.clone()))
        .all(&state.db)
        .await?;
    let mut approved: BTreeMap<UserId, HashSet<CommitId>> = BTreeMap::new();
    for row in found {
        if let Some(commit) = CommitId::try_from_hex(&row.commit_id) {
            approved.entry(row.user_id).or_default().insert(commit);
        }
    }
    Ok(approved)
}

/// Whether revision `latest` proposed the commit `head`, which its target didn't have then.
fn proposed(
    snapshot: &Snapshot,
    latest: &proposal_revision::Model,
    head: &CommitId,
) -> ApiResult<bool> {
    let base = rows::commit_id(&latest.base_commit_id)?;
    if latest.head_commit_id != head.hex() {
        return Ok(false);
    }
    Ok(snapshot.project().with_graph(|graph| {
        let nodes = graph
            .lookup(head.as_bytes())
            .zip(graph.lookup(base.as_bytes()));
        nodes.is_some_and(|(head, base)| !graph.missing(&[head], &[base]).is_empty())
    }))
}

/// Evaluates a proposal against the current view (see [`GateError`] for what can be missing).
async fn evaluate(
    state: &AppState,
    inputs: &Inputs,
    project_row: &project::Model,
    row: &Row,
    latest: Option<&proposal_revision::Model>,
    groups: &[proposal_merge_group::Model],
    dependencies: &DependencyGate,
) -> ApiResult<Evaluation> {
    let proposal = &row.proposal;
    let active = row.is_active();
    let live = |kind, name: &str| {
        rows::view_target(&inputs.view, kind, name)
            .and_then(pb::RefTarget::as_normal)
            .map(|id| hex::encode(id))
    };
    let mut gate_error = None;
    let (mut head, mut base) = (None, None);
    if active {
        head = live(rows::source_kind(proposal), &proposal.source_ref);
        base = live(pb::RefKind::Bookmark, &proposal.to_bookmark);
        if base.is_none() {
            gate_error = Some(GateError::TargetMissing);
        } else if head.is_none() {
            gate_error = Some(GateError::SourceMissing);
        }
    }
    head = head.or_else(|| latest.map(|revision| revision.head_commit_id.clone()));
    base = base.or_else(|| latest.map(|revision| revision.base_commit_id.clone()));
    let mut complexity = ComplexityGate::default();
    let stack = match (&head, &base) {
        (Some(head), Some(base)) => {
            let (base, head) = (rows::commit_id(base)?, rows::commit_id(head)?);
            let loaded = async {
                let mut stack = stack::load(&inputs.snapshot, &base, &head).await?;
                // A source that was moved back to the target proposes nothing. The changes of one
                // that stayed landed, which a merge can record.
                if active
                    && stack.is_empty()
                    && let Some(latest) = latest
                    && proposed(&inputs.snapshot, latest, &head)?
                {
                    stack = stack::load_landed(&inputs.snapshot, &base, &head).await?;
                }
                if active {
                    complexity = merge::complexity(&inputs.snapshot, &stack).await?;
                }
                stack
                    .verify_signatures(&state.db, &inputs.keys, &project_row.id)
                    .await?;
                Ok(stack)
            };
            match loaded.await {
                Ok(stack) => Some(stack),
                Err(err) if stack::unreadable(&err) || timed_out(&err) => {
                    tracing::info!(number = row.number, "proposal stack unavailable: {err}");
                    if active {
                        gate_error.get_or_insert(GateError::StackUnavailable);
                    }
                    None
                }
                Err(err) => return Err(err),
            }
        }
        _ => None,
    };
    let cuts = rows::cut_ids(groups);
    // A merged proposal's groups are all frozen: its (empty) final stack has no unmerged group.
    let partition = stack
        .as_ref()
        .filter(|_| proposal.state != ProposalState::Merged)
        .map(|stack| stack.partition(&cuts));
    let mut approvals = Vec::new();
    let mut gates = Vec::new();
    if let (Some(stack), Some(partition)) = (&stack, &partition) {
        let approved = approved(state, &proposal.id).await?;
        approvals = stack::approvals(stack, &partition.groups, &approved)
            .into_iter()
            .map(|users| {
                users
                    .into_iter()
                    .filter(|user| *user != proposal.author_id)
                    .collect::<Vec<_>>()
            })
            .collect();
        if active && gate_error.is_none() {
            let maintainers =
                maintainers(state, &project_row.id, approvals.iter().flatten()).await?;
            let drafts = stack.draft_changes(partition, &rows::drafts(groups));
            let statuses: Vec<GroupStatus> = partition
                .groups
                .iter()
                .zip(&approvals)
                .map(|(group, approvers)| GroupStatus {
                    draft: proposal.state == ProposalState::Draft || stack.holds(group, &drafts),
                    approvals: approvers
                        .iter()
                        .filter(|user| maintainers.contains(*user))
                        .count(),
                    total_approvals: approvers.len(),
                })
                .collect();
            let checks = if inputs.checks {
                checks_gates(state, &proposal.id, stack, &partition.groups).await?
            } else {
                Vec::new()
            };
            gates = stack::gates(
                stack,
                &partition.groups,
                &statuses,
                &inputs.rules,
                inputs.role,
                &checks,
                dependencies,
                &complexity,
            );
        }
    }
    Ok(Evaluation {
        head,
        base,
        gate_error,
        stack,
        partition,
        approvals,
        gates,
    })
}

/// The checks gate of each unmerged group, from the recorded run of its tip commit: a passed
/// run counts only when it was exported on the same base the merge would rebase onto, so a
/// moved trunk or a pushed source invalidates it.
async fn checks_gates(
    state: &AppState,
    proposal_id: &ProposalId,
    stack: &Stack,
    groups: &[stack::Group],
) -> ApiResult<Vec<ChecksGate>> {
    let mut gates = Vec::with_capacity(groups.len());
    for group in groups {
        let Some(tip) = stack.tip(group) else {
            gates.push(ChecksGate::of(ChecksStatus::Missing));
            continue;
        };
        let commit = tip.commit_id.hex();
        let local = state.ci.is_some();
        let run = ci::recorded_run(&state.db, proposal_id.as_str(), &commit, local);
        let status = match run.await? {
            // A run without its recorded base (or on another base) does not cover this
            // candidate: the trunk moved or the run predates identity.
            Some(run) if run.base_commit_id.as_deref() == Some(stack.base().hex().as_str()) => {
                checks_status(run.status)
            }
            _ => ChecksStatus::Missing,
        };
        gates.push(ChecksGate::of(status));
    }
    Ok(gates)
}

/// Maps a recorded run's [`CheckStatus`](crate::server::ci::CheckStatus) to the gate's view of
/// it: still-running runs do not satisfy the gate.
fn checks_status(status: crate::server::ci::CheckStatus) -> ChecksStatus {
    use crate::server::ci::CheckStatus as Run;
    match status {
        Run::Passed => ChecksStatus::Passed,
        Run::Failed | Run::Error | Run::TimedOut => ChecksStatus::Failed,
        Run::Queued | Run::Running => ChecksStatus::Pending,
    }
}

/// The users among `users` who maintain the project ([`can_maintain`]) and are not banned: only
/// their approvals count toward the approval gate.
pub(super) async fn maintainers<'a>(
    state: &AppState,
    project_id: &ProjectId,
    users: impl IntoIterator<Item = &'a UserId>,
) -> ApiResult<HashSet<UserId>> {
    let ids: BTreeSet<UserId> = users.into_iter().cloned().collect();
    let mut found = HashSet::new();
    if ids.is_empty() {
        return Ok(found);
    }
    for user in user::Entity::find()
        .filter(user::Column::Id.is_in(ids))
        .filter(auth::not_banned())
        .all(&state.db)
        .await?
    {
        if can_maintain(&state.db, project_id, &user).await? {
            found.insert(user.id);
        }
    }
    Ok(found)
}

/// Usernames by user ID.
pub(crate) async fn usernames(
    state: &AppState,
    ids: impl IntoIterator<Item = UserId>,
) -> ApiResult<HashMap<UserId, String>> {
    let ids: BTreeSet<UserId> = ids.into_iter().collect();
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    Ok(user::Entity::find()
        .filter(user::Column::Id.is_in(ids))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|user| (user.id, user.username))
        .collect())
}

/// The issues each proposal closes, as (proposal, number, issue).
async fn linked_issues(
    state: &AppState,
    proposal_ids: Vec<ProposalId>,
) -> ApiResult<HashMap<ProposalId, Vec<(i64, issue::Model)>>> {
    let links = proposal_issue::Entity::find()
        .filter(proposal_issue::Column::ProposalId.is_in(proposal_ids))
        .all(&state.db)
        .await?;
    if links.is_empty() {
        return Ok(HashMap::new());
    }
    let issue_ids: BTreeSet<IssueId> = links.iter().map(|link| link.issue_id.clone()).collect();
    let issues: HashMap<IssueId, (i64, issue::Model)> = issue::Entity::find()
        .find_also_related(work_item::Entity)
        .filter(issue::Column::Id.is_in(issue_ids))
        .all(&state.db)
        .await?
        .into_iter()
        .filter_map(|(issue, item)| Some((issue.id.clone(), (i64::from(item?.scoped_id), issue))))
        .collect();
    let mut linked: HashMap<ProposalId, Vec<(i64, issue::Model)>> = HashMap::new();
    for link in links {
        if let Some(issue) = issues.get(&link.issue_id) {
            linked
                .entry(link.proposal_id)
                .or_default()
                .push(issue.clone());
        }
    }
    for issues in linked.values_mut() {
        issues.sort_by_key(|(number, _)| *number);
    }
    Ok(linked)
}

/// The merged groups among `groups`, in merge order.
pub(super) fn frozen(groups: &[proposal_merge_group::Model]) -> Vec<&proposal_merge_group::Model> {
    let mut merged: Vec<&proposal_merge_group::Model> = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .collect();
    merged.sort_by_key(|group| group.merge_order);
    merged
}

/// The original change IDs a frozen group landed.
fn frozen_change_ids(group: &proposal_merge_group::Model) -> Vec<String> {
    group
        .merged_change_ids
        .as_ref()
        .and_then(|ids| serde_json::from_value(ids.clone()).ok())
        .unwrap_or_default()
}

/// The commits the frozen groups of proposal `#number` put on the target
/// (`merged_base_commit_id..merged_head_commit_id` of each, in merge order); a group whose
/// range cannot be read is left out (logged).
async fn landed_commits(
    state: &AppState,
    target: &Target,
    inputs: &Inputs,
    groups: &[proposal_merge_group::Model],
    number: i32,
) -> ApiResult<Vec<StackCommit>> {
    let mut commits = Vec::new();
    for group in frozen(groups) {
        let (Some(base), Some(head)) = (&group.merged_base_commit_id, &group.merged_head_commit_id)
        else {
            continue;
        };
        let loaded = stack::load(
            &inputs.snapshot,
            &rows::commit_id(base)?,
            &rows::commit_id(head)?,
        )
        .await;
        match loaded {
            Ok(stack) => commits.extend_from_slice(stack.commits()),
            Err(err) if stack::unreadable(&err) || timed_out(&err) => {
                tracing::info!(
                    number,
                    "landed commits of a merged group unavailable: {err}"
                );
            }
            Err(err) => return Err(err),
        }
    }
    stack::verify_signatures(&state.db, &inputs.keys, &target.row.id, &mut commits).await?;
    Ok(commits)
}

/// The summary of the proposal `loaded` of the project at `path`, whose merge rules are `rules`.
fn summary(
    path: &str,
    rules: &MergeRules,
    loaded: &Loaded,
    names: &HashMap<UserId, String>,
    closes: &[(i64, issue::Model)],
) -> ProposalSummary {
    let Loaded {
        row,
        latest,
        groups,
        evaluation,
    } = loaded;
    let proposal = &row.proposal;
    let merged_groups = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .count();
    ProposalSummary {
        id: proposal.id.to_string(),
        number: i64::from(row.number),
        repo: ProposalRepo::of(path),
        title: proposal.name.clone(),
        state: proposal.state,
        source_kind: proposal.source_kind,
        source_ref: proposal.source_ref.clone(),
        to_bookmark: proposal.to_bookmark.clone(),
        author: names.get(&proposal.author_id).cloned().unwrap_or_default(),
        head_commit_id: evaluation.head.clone(),
        base_commit_id: evaluation.base.clone(),
        revision: latest.as_ref().map(|revision| i64::from(revision.version)),
        // A merged proposal's changes are the ones its groups landed (its final stack is empty).
        head_change_id: if proposal.state == ProposalState::Merged {
            frozen(groups)
                .last()
                .and_then(|group| frozen_change_ids(group).pop())
        } else {
            evaluation
                .stack
                .as_ref()
                .and_then(|stack| stack.commits().last())
                .map(|commit| commit.change_id.reverse_hex())
        },
        change_count: if proposal.state == ProposalState::Merged {
            Some(saturating_i64(
                frozen(groups)
                    .into_iter()
                    .map(|group| frozen_change_ids(group).len())
                    .sum::<usize>(),
            ))
        } else {
            evaluation
                .stack
                .as_ref()
                .map(|stack| saturating_i64(stack.len()))
        },
        group_count: saturating_i64(merged_groups + evaluation.unmerged_groups(row, groups)),
        merged_groups: saturating_i64(merged_groups),
        next_group_mergeable: evaluation.next_mergeable(),
        checks_required: rules.checks_pass,
        gate_error: evaluation.gate_error,
        closes: closes.iter().map(|(number, _)| *number).collect(),
        created_at: proposal.created_at,
        updated_at: proposal.updated_at,
        merged_at: proposal.merged_at,
        closed_at: proposal.closed_at,
        snippet: None,
    }
}

/// A page of the proposals of the project at `path` and its subprojects, filtered before
/// pagination. Each proposal is evaluated in its own repository, with the gates and rules there.
pub async fn list<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    filter: ProposalFilter,
) -> ApiResult<ProposalPage> {
    let caller = caller.into();
    let repos = repositories(state, path, filter.repo).await?;
    let ids: Vec<ProjectId> = repos.iter().map(|repo| repo.id.clone()).collect();
    let limit = filter
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let mut query = proposal::Entity::find()
        .find_also_related(work_item::Entity)
        .filter(work_item::Column::ProjectId.is_in(ids.clone()));
    if let Some(proposal_state) = filter.state {
        query = query.filter(proposal::Column::State.eq(proposal_state));
    }
    if let Some(source_ref) = &filter.source_ref {
        query = query.filter(proposal::Column::SourceRef.eq(source_ref.as_str()));
    }
    if let Some(author) = &filter.author {
        let found = user::Entity::find()
            .filter(user::Column::Username.eq(author.as_str()))
            .one(&state.db)
            .await?;
        let Some(author) = found else {
            return Ok(ProposalPage::default());
        };
        query = query.filter(proposal::Column::AuthorId.eq(author.id));
    }
    let mut snippets = HashMap::new();
    let mut ranked = false;
    if let Some(search) = filter
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
    {
        if let Some(number) = search
            .strip_prefix('#')
            .and_then(|id| id.parse::<i32>().ok())
        {
            query = query.filter(work_item::Column::ScopedId.eq(number));
        } else {
            if search.len() > 512 {
                return Err(ApiError::bad_request(
                    "bad_search",
                    "Proposal search is too long",
                ));
            }
            let mut hits = state
                .work_item_search
                .proposals(&ids, search)
                .await
                .map_err(|err| ApiError::internal(format!("Searching proposals: {err:#}")))?;
            if hits.is_empty() {
                return Ok(ProposalPage::default());
            }
            let ids = ranked_ids(&hits).map_err(|err| ApiError::internal(err.to_string()))?;
            let join =
                TableRef::FunctionCall(Func::cust("json_each").arg(ids), "search_hit".into_iden());
            QuerySelect::query(&mut query).join(
                JoinType::InnerJoin,
                join,
                Expr::col((proposal::Entity, proposal::Column::Id)).equals(("search_hit", "value")),
            );
            if matches!(filter.sort, ProposalSort::Relevance) {
                QuerySelect::query(&mut query).order_by(("search_hit", "key"), Order::Asc);
                ranked = true;
            }
            snippets = hits
                .drain(..)
                .map(|mut hit| {
                    let snippet = SearchSnippet::from_hit(&mut hit);
                    (hit.id, snippet)
                })
                .collect();
        }
    }
    let query = if ranked {
        query
    } else if matches!(filter.sort, ProposalSort::Oldest) {
        query
            .order_by_asc(proposal::Column::CreatedAt)
            .order_by_asc(work_item::Column::ScopedId)
    } else {
        query
            .order_by_desc(proposal::Column::UpdatedAt)
            .order_by_desc(work_item::Column::ScopedId)
    };
    // Readiness depends on the stack and caller. Walk bounded candidate pages against one
    // snapshot and count only ready proposals toward the requested offset and limit.
    let batch_limit = if filter.ready_only {
        MAX_LIST_LIMIT
    } else {
        limit + 1
    };
    if i64::try_from(filter.offset).is_err() {
        return Err(ApiError::bad_request(
            "bad_parameter",
            "the offset is too large",
        ));
    }
    let mut offset = if filter.ready_only { 0 } else { filter.offset };
    let mut skip = if filter.ready_only { filter.offset } else { 0 };
    let page = async |offset| {
        query
            .clone()
            .offset(offset)
            .limit(batch_limit)
            .all(&state.db)
            .await
    };
    let mut candidates = page(offset).await?;
    if candidates.is_empty() {
        return Ok(ProposalPage::default());
    }
    // Loaded for the repositories that have a candidate.
    let mut evaluated: HashMap<ProjectId, (Target, Inputs)> = HashMap::new();
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut found: Vec<(ProjectId, Loaded)> = Vec::with_capacity(limit);
    let mut more = false;
    'pages: loop {
        let count = u64::try_from(candidates.len()).unwrap_or(u64::MAX);
        let mut dependencies = links::dependency_gates(
            &state.db,
            caller.map(|caller| &caller.id),
            candidates.iter().map(|(proposal, _)| proposal),
        )
        .await?;
        for (proposal, item) in candidates {
            let Some(item) = item else { continue };
            if !filter.ready_only && found.len() == limit {
                more = true;
                break 'pages;
            }
            let row = Row {
                proposal,
                number: item.scoped_id,
            };
            let dependencies = dependencies.remove(&row.proposal.id).unwrap_or_default();
            let (target, inputs) = match evaluated.entry(item.project_id.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let repo = repos.iter().find(|repo| repo.id == item.project_id);
                    let repo = repo.ok_or_else(|| {
                        ApiError::internal("a listed proposal is of another project")
                    })?;
                    let target = target(state, &reads::project_path(&repo.path)?).await?;
                    let inputs = Inputs::load(state, &target, caller).await?;
                    entry.insert((target, inputs))
                }
            };
            let loaded = load_with(state, target, inputs, row, dependencies).await?;
            if filter.ready_only {
                if !loaded.evaluation.next_mergeable() {
                    continue;
                }
                if skip != 0 {
                    skip -= 1;
                    continue;
                }
                if found.len() == limit {
                    more = true;
                    break 'pages;
                }
            }
            found.push((item.project_id, loaded));
        }
        if count < batch_limit || !filter.ready_only {
            break;
        }
        offset += count;
        candidates = page(offset).await?;
    }
    let authors = usernames(
        state,
        found
            .iter()
            .map(|(_, loaded)| loaded.row.proposal.author_id.clone()),
    )
    .await?;
    let mut issues = linked_issues(
        state,
        found
            .iter()
            .map(|(_, loaded)| loaded.row.proposal.id.clone())
            .collect(),
    )
    .await?;
    let proposals = found
        .into_iter()
        .map(|(project, loaded)| {
            let (target, inputs) = &evaluated[&project];
            let id = &loaded.row.proposal.id;
            let closes = issues.remove(id).unwrap_or_default();
            let mut item = summary(&target.row.path, &inputs.rules, &loaded, &authors, &closes);
            item.snippet = snippets.remove(id.as_str());
            item
        })
        .collect();
    Ok(ProposalPage { proposals, more })
}

/// The projects whose proposals a list of the project at `path` covers: its family, or only the
/// `repo` of it, which may be none.
pub(super) async fn repositories(
    state: &AppState,
    path: &ProjectPath,
    repo: Option<ProposalRepo>,
) -> ApiResult<Vec<project::Model>> {
    let row = projects::find_by_path(&state.db, path.as_str())
        .await?
        .ok_or_else(|| ApiError::project_not_found(path))?;
    let mut family = subprojects::family(&state.db, &row).await?;
    family.retain(|project| repo.is_none_or(|repo| ProposalRepo::of(&project.path) == repo));
    Ok(family)
}

/// The first line of a description.
pub(super) fn first_line(description: &str) -> String {
    description.lines().next().unwrap_or_default().to_owned()
}

/// Proposal `#number` of the project at `path`, as `caller` sees it.
pub async fn detail<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let caller = caller.into();
    let target = target(state, path).await?;
    let row = find(state, &target, number).await?;
    let can_edit = match caller {
        Some(caller) => can_edit(state, &target.row.id, &row, caller).await?,
        None => false,
    };
    let inputs = Inputs::load(state, &target, caller).await?;
    let loaded = load(state, &target, &inputs, row).await?;
    let Loaded {
        row,
        latest,
        groups,
        evaluation,
    } = &loaded;
    let proposal = &row.proposal;
    let mut user_ids: Vec<UserId> = vec![proposal.author_id.clone()];
    user_ids.extend(
        latest
            .as_ref()
            .and_then(|revision| revision.actor_id.clone()),
    );
    user_ids.extend(groups.iter().filter_map(|group| group.merged_by_id.clone()));
    user_ids.extend(evaluation.approvals.iter().flatten().cloned());
    let names = usernames(state, user_ids).await?;
    let issues = linked_issues(state, vec![proposal.id.clone()])
        .await?
        .remove(&proposal.id)
        .unwrap_or_default();

    // A merged proposal shows the commits its groups put on the target.
    let snapshot = &inputs.snapshot;
    let shown: Vec<StackCommit> = if proposal.state == ProposalState::Merged {
        landed_commits(state, &target, &inputs, groups, row.number).await?
    } else {
        evaluation
            .stack
            .as_ref()
            .map(|stack| stack.commits().to_vec())
            .unwrap_or_default()
    };
    let ids: Vec<CommitId> = shown
        .iter()
        .map(|commit| commit.commit_id.clone())
        .collect();
    let descriptions = if ids.is_empty() {
        Vec::new()
    } else {
        snapshot
            .with_repo(move |repo| {
                ids.iter()
                    .map(|id| {
                        futures::executor::block_on(repo.store().get_commit_async(id))
                            .map(|commit| first_line(commit.description()))
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>()
            })
            .await?
    };
    let commits: Vec<ProposalCommit> = shown
        .iter()
        .zip(descriptions)
        .map(|(commit, description)| ProposalCommit {
            commit_id: commit.commit_id.hex(),
            change_id: commit.change_id.reverse_hex(),
            change_id_hex: commit.change_id.hex(),
            description,
            conflicted: commit.conflicted,
            signed: commit.signed,
            verified: commit.is_verified(inputs.rules.server_signed),
            verified_signer: commit.signature.signer().map(str::to_owned),
            server_signature: commit
                .signature
                .by_server()
                .map(|signed| signed.names.clone()),
        })
        .collect();

    let name_of = |id: &UserId| names.get(id).cloned();
    let mut group_views: Vec<ProposalGroup> = frozen(groups)
        .into_iter()
        .map(|group| ProposalGroup {
            id: group.id.to_string(),
            title: group.title.clone(),
            state: group.state,
            boundary_change_id: group.boundary_change_id.clone(),
            change_ids: frozen_change_ids(group),
            tip_commit_id: group.merged_head_commit_id.clone(),
            approved_by: Vec::new(),
            gates: None,
            merge_order: group.merge_order.map(i64::from),
            merge_strategy: group.merge_strategy,
            merged_by: group.merged_by_id.as_ref().and_then(name_of),
            merged_base_commit_id: group.merged_base_commit_id.clone(),
            merged_head_commit_id: group.merged_head_commit_id.clone(),
            merged_at: group.merged_at,
        })
        .collect();
    let mut cut_issues = Vec::new();
    match (&evaluation.stack, &evaluation.partition) {
        (Some(stack), Some(partition)) => {
            for (index, group) in partition.groups.iter().enumerate() {
                let found = row_of(groups, group);
                let mut view = ProposalGroup::unmerged(
                    found.map(|row| row.id.to_string()).unwrap_or_default(),
                    found.and_then(|row| row.title.clone()),
                    found.map_or(ProposalGroupState::Open, |row| row.state),
                    group.boundary.as_ref().map(ChangeId::reverse_hex),
                );
                view.change_ids = stack
                    .group_commits(group)
                    .iter()
                    .map(|commit| commit.change_id.reverse_hex())
                    .collect();
                view.tip_commit_id = stack.tip(group).map(|commit| commit.commit_id.hex());
                view.approved_by = evaluation
                    .approvals
                    .get(index)
                    .into_iter()
                    .flatten()
                    .filter_map(name_of)
                    .collect();
                view.gates = evaluation.gates.get(index).cloned();
                group_views.push(view);
            }
            cut_issues = partition
                .issues
                .iter()
                .map(|issue| ProposalCutIssue {
                    change_id: issue.change_id.reverse_hex(),
                    problem: issue.problem,
                })
                .collect();
        }
        _ if proposal.state != ProposalState::Merged => {
            let mut rest: Vec<&proposal_merge_group::Model> = groups
                .iter()
                .filter(|group| group.state != ProposalGroupState::Merged)
                .collect();
            // Cut rows in creation order, then the tail.
            rest.sort_by_key(|group| group.boundary_change_id.is_none());
            group_views.extend(rest.into_iter().map(|group| {
                ProposalGroup::unmerged(
                    group.id.to_string(),
                    group.title.clone(),
                    group.state,
                    group.boundary_change_id.clone(),
                )
            }));
        }
        _ => {}
    }
    let valid_cuts = evaluation
        .stack
        .as_ref()
        .filter(|_| can_edit && row.is_active() && evaluation.gate_error.is_none())
        .map(|stack| {
            stack
                .choke_points()
                .map(|index| &stack.commits()[index].change_id)
                .filter(|id| stack.cut_index(id).is_ok())
                .map(ChangeId::reverse_hex)
                .collect()
        })
        .unwrap_or_default();

    let fork_commit_id = if proposal.state == ProposalState::Merged {
        frozen(groups)
            .first()
            .and_then(|group| group.merged_base_commit_id.clone())
    } else if let Some(stack) = &evaluation.stack {
        let range = (stack.start().clone(), stack.head().clone());
        match snapshot.combined_base(vec![range]).await {
            Err(err) if timed_out(&err) => None,
            base => base?.map(|id| id.hex()),
        }
    } else {
        None
    };

    Ok(ProposalDetail {
        proposal: summary(&target.row.path, &inputs.rules, &loaded, &names, &issues),
        fork_commit_id,
        body: proposal.body.clone(),
        issues: issues
            .iter()
            .map(|(number, issue)| LinkedIssue {
                number: *number,
                title: issue.name.clone(),
                state: issue.state,
            })
            .collect(),
        latest_revision: latest
            .as_ref()
            .map(|revision| ProposalRevisionView::of(revision, &names)),
        commits,
        groups: group_views,
        cut_issues,
        valid_cuts,
        can_edit,
        viewer_is_author: caller.is_some_and(|caller| proposal.author_id == caller.id),
    })
}

/// Proposal `#number` with its stack as the current view sees it, for the review data
/// ([`super::reviews`], [`super::evolution`]).
pub(super) struct Current {
    pub row: Row,
    pub groups: Vec<proposal_merge_group::Model>,
    pub snapshot: Snapshot,
    /// The stack, when it could be read (the latest revision's when a ref is missing).
    pub stack: Option<Stack>,
    pub partition: Option<Partition>,
}

/// Loads proposal `#number` of the project at `path` with its current stack.
pub(super) async fn current<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<Current> {
    let caller = caller.into();
    let target = target(state, path).await?;
    current_in(state, caller, &target, number).await
}

/// [`current`] in the project `target`.
pub(super) async fn current_in<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    target: &Target,
    number: i32,
) -> ApiResult<Current> {
    let caller = caller.into();
    let row = find(state, target, number).await?;
    let inputs = Inputs::load(state, target, caller).await?;
    let loaded = load(state, target, &inputs, row).await?;
    Ok(Current {
        row: loaded.row,
        groups: loaded.groups,
        snapshot: inputs.snapshot,
        stack: loaded.evaluation.stack,
        partition: loaded.evaluation.partition,
    })
}

/// Proposal `#number` of the project at `path`, without its stack.
pub(super) async fn find_row(state: &AppState, path: &ProjectPath, number: i32) -> ApiResult<Row> {
    let target = target(state, path).await?;
    find(state, &target, number).await
}
