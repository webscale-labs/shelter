//! The proposal lifecycle (P4): create, edit, draft/ready, close/reopen, cut points, and the reads
//! behind the list and the detail. The REST API ([`crate::server::rest`]) and the Treat RPCs
//! ([`super::rpc`]) call these.
//!
//! - Create: a bookmark proposal needs its bookmark on the server, and no other draft or open
//!   proposal from it (`409 proposal_exists`). An anonymous one names its head and the uploaded
//!   packs holding it; its stack is read from the packs before they are published. The target
//!   bookmark defaults to the project's default bookmark and must exist. An empty stack (the head
//!   is an ancestor of the base) is `400 empty_proposal`, an invalid cut `400 bad_cut`, both
//!   before anything is written. The rows (work item with the next scoped number, proposal, tail
//!   group, a group per cut, linked issues) commit in one transaction; an anonymous proposal then
//!   publishes `pr-N` with [`Authority::Server`] (a failure deletes the rows), and the indexer
//!   records revision 1.
//! - Writes need the author or a maintainer ([`can_maintain`]) (`403 not_allowed`); a merged
//!   proposal is immutable (`409 proposal_merged`). Closing an anonymous proposal deletes `pr-N`
//!   (publishing pins its head); reopening recreates it at the latest revision's head. Reopening a
//!   bookmark proposal needs its bookmark. Cut edits need a draft or open proposal and are
//!   validated against the current stack. Each records its event.
//! - Writes hold the project's [`indexer::lock`], so they never interleave with the indexer's
//!   cut reconciliation.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait, DbErr, EntityTrait,
    QueryFilter, QueryOrder, QuerySelect, SqlErr, TransactionTrait,
};
use serde::Deserialize;
use serde_json::json;
use shelter_proto::ids::to_hex;
use shelter_proto::pb;
use shelter_proto::refs::proposal_ref_name;
use treat::axum::http::StatusCode;

use super::dto::{
    GateError, LinkedIssue, ProposalCommit, ProposalCutIssue, ProposalDetail, ProposalGroup,
    ProposalPage, ProposalRevisionView, ProposalSummary,
};
use super::indexer;
use super::rows;
use super::rows::{Row, db_err};
use super::stack;
use super::stack::{
    CutProblem, GroupStatus, MAX_STACK_COMMITS, MergeGates, MergeSettings, Partition, Stack,
    StackCommit,
};
use crate::AppState;
use crate::server::db::next_work_item_scoped_id;
use crate::server::entities::{
    issue, project, project_collaborator, proposal, proposal_issue, proposal_merge_group,
    proposal_review, proposal_review_commit, proposal_revision, user, work_item,
};
use crate::server::enums::{
    ProjectRole, ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState,
    WorkItemKind,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects;
use crate::server::projects::can_maintain;
use crate::server::push;
use crate::server::push::{Authority, PushContext};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{
    IssueId, ProposalId, ProposalMergeGroupId, ProposalReviewId, UserId, WorkItemId,
};

/// Most proposals a list returns per page, and its default page size.
pub const MAX_LIST_LIMIT: u64 = 100;
const DEFAULT_LIST_LIMIT: u64 = 50;
/// Attempts to allocate a scoped number before a create gives up.
const CREATE_ATTEMPTS: usize = 5;
/// The `client` of the operations the server publishes for proposals.
pub(super) const CLIENT: &str = "shelter-server";

/// The body of `POST …/-/proposals` (C5).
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
    /// Numbers of issues of the project the proposal closes.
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

/// The body of `PATCH …/-/proposals/{n}` (C5). `state` takes `draft`, `open` (also reopening a
/// closed proposal), or `closed`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalPatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub state: Option<ProposalState>,
}

/// The query of a proposal list.
#[derive(Clone, Debug, Default)]
pub struct ProposalFilter {
    pub state: Option<ProposalState>,
    /// The author's username.
    pub author: Option<String>,
    pub source_ref: Option<String>,
    pub offset: u64,
    /// At most [`MAX_LIST_LIMIT`]; defaults to 50.
    pub limit: Option<u64>,
}

/// A project as both stores know it.
pub(super) struct Target {
    pub(super) row: project::Model,
    pub(super) project: Arc<Project>,
}

pub(super) async fn target(state: &AppState, path: &ProjectPath) -> ApiResult<Target> {
    let row = project::Entity::find()
        .filter(project::Column::Path.eq(path.as_str()))
        .one(&state.db)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::not_found("project_not_found", format!("project {path} not found"))
        })?;
    let project = state.registry.get(path).await?;
    project.refresh().await?;
    Ok(Target { row, project })
}

pub(super) async fn find(state: &AppState, target: &Target, number: i32) -> ApiResult<Row> {
    rows::by_number(&state.db, &target.row.id, number)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::not_found(
                "proposal_not_found",
                format!("proposal #{number} not found in {}", target.row.path),
            )
        })
}

/// Fails unless `caller` is the proposal's author or maintains the project.
async fn authorize(
    state: &AppState,
    target: &Target,
    row: &Row,
    caller: &user::Model,
) -> ApiResult<()> {
    if row.proposal.author_id == caller.id
        || can_maintain(&state.db, &target.row.id, caller)
            .await
            .map_err(db_err)?
    {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "not_allowed",
        format!(
            "only the author or a maintainer may change proposal #{}",
            row.number
        ),
    ))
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

/// The caller's role for the merge gates: `admin` for a server admin or the owner, else an
/// accepted collaborator's role.
pub(super) async fn role(
    state: &AppState,
    project: &project::Model,
    caller: &user::Model,
) -> ApiResult<Option<ProjectRole>> {
    if caller.is_admin || project.owner_id.as_ref() == Some(&caller.id) {
        return Ok(Some(ProjectRole::Admin));
    }
    let collaborator = project_collaborator::Entity::find()
        .filter(project_collaborator::Column::ProjectId.eq(project.id.clone()))
        .filter(project_collaborator::Column::UserId.eq(caller.id.clone()))
        .filter(project_collaborator::Column::PendingInvite.eq(false))
        .one(&state.db)
        .await
        .map_err(db_err)?;
    Ok(collaborator.map(|collaborator| collaborator.role))
}

fn title(title: &str) -> ApiResult<String> {
    let title = title.trim();
    if title.is_empty() {
        return Err(ApiError::bad_request(
            "bad_title",
            "a proposal needs a title",
        ));
    }
    Ok(title.to_owned())
}

/// A full change ID in jj's reverse hex.
fn change_id(text: &str) -> ApiResult<ChangeId> {
    ChangeId::try_from_reverse_hex(text)
        .filter(|id| !id.as_bytes().is_empty())
        .ok_or_else(|| {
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
fn bookmark_head<'a>(view: &'a pb::View, name: &str) -> ApiResult<&'a Bytes> {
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

pub(super) fn commit_id(hex: &str) -> ApiResult<CommitId> {
    CommitId::try_from_hex(hex)
        .ok_or_else(|| ApiError::internal(format!("bad commit ID {hex:?} in a proposal row")))
}

fn stack_too_large() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "stack_too_large",
        format!("the stack has more than {MAX_STACK_COMMITS} commits"),
    )
}

/// Whether a database error is a unique constraint violation (a scoped number taken
/// concurrently).
fn is_unique_violation(err: &DbErr) -> bool {
    matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_)))
}

/// Publishes one change of a proposal ref with [`Authority::Server`] and moves the `projects`
/// row forward; gives the new operation's sequence number. A rejection is `409 stale_state`.
async fn publish_ref(
    state: &AppState,
    project: &Project,
    name: &str,
    expected: Option<pb::RefTarget>,
    new_target: Option<Bytes>,
    packs: Vec<String>,
    description: String,
) -> ApiResult<u64> {
    let context = PushContext::default();
    let response = push::publish(
        project,
        push::Publish {
            packs,
            pack: Bytes::new(),
            updates: vec![(
                pb::RefKind::Proposal,
                pb::RefUpdate {
                    name: name.to_owned(),
                    expected,
                    new_target: new_target.map(pb::RefTarget::normal),
                    force: false,
                },
            )],
            pins: Vec::new(),
            description,
            client: CLIENT.to_owned(),
            context: &context,
            authority: Authority::Server,
        },
    )
    .await?;
    if !response.accepted {
        let reasons: Vec<&str> = response
            .results
            .iter()
            .map(|result| result.message.as_str())
            .filter(|message| !message.is_empty())
            .collect();
        return Err(ApiError::conflict(
            "stale_state",
            format!("{}: {}", response.message, reasons.join("; ")),
        ));
    }
    let op = project.current_op();
    if let Some(row) = projects::from_info(&project.info(), op.timestamp_millis)
        && let Err(err) = projects::advance(state, row).await
    {
        tracing::warn!(project = %project.key, "the projects table missed an update: {err}");
    }
    Ok(response.op_seq)
}

/// Runs the indexer after a write; a failure is logged, since the write already happened and the
/// next run catches up.
async fn index(state: &AppState, project: &Arc<Project>, actor: Option<(u64, UserId)>) {
    if let Err(err) = indexer::index_project(state, project, actor).await {
        tracing::warn!(project = %project.key, "proposal indexing failed: {err}");
    }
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
    project.with_graph(|graph| {
        let base_node = graph.lookup(base).ok_or_else(|| {
            ApiError::internal(format!(
                "bookmark target {} is not in the graph",
                to_hex(base)
            ))
        })?;
        let unknown = |id: &Bytes| {
            ApiError::bad_request(
                "unknown_commit",
                format!(
                    "commit {} is not on the server and not in the uploaded packs",
                    to_hex(id)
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
                return Err(stack_too_large());
            }
            todo.push((id.clone(), true));
            for parent in commit.parents.iter().rev() {
                todo.push((parent.clone(), false));
            }
        }
        let server = graph.missing(&frontier, &[base_node]);
        if server.len() + new.len() > MAX_STACK_COMMITS {
            return Err(stack_too_large());
        }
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
        Ok(Stack::new(
            CommitId::new(base.to_vec()),
            CommitId::new(head.to_vec()),
            commits,
        ))
    })
}

/// The issue IDs of the issue numbers `closes`; an unknown number is `400 issue_not_found`.
async fn issue_ids(state: &AppState, target: &Target, closes: &[i64]) -> ApiResult<Vec<IssueId>> {
    let numbers: BTreeSet<i64> = closes.iter().copied().collect();
    let mut ids = Vec::with_capacity(numbers.len());
    for number in numbers {
        let found = i32::try_from(number).ok().map(|number| {
            issue::Entity::find()
                .inner_join(work_item::Entity)
                .filter(work_item::Column::ProjectId.eq(target.row.id.clone()))
                .filter(work_item::Column::ScopedId.eq(number))
                .filter(work_item::Column::Kind.eq(WorkItemKind::Issue))
                .one(&state.db)
        });
        let found = match found {
            Some(query) => query.await.map_err(db_err)?,
            None => None,
        };
        let issue = found.ok_or_else(|| {
            ApiError::bad_request("issue_not_found", format!("issue #{number} not found"))
        })?;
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
    let name = title(&input.title)?;
    let target = target(state, path).await?;
    let project = target.project.clone();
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
    let issues = issue_ids(state, &target, &input.closes).await?;
    let (source_kind, bookmark, stack, packs) = match &input.source {
        ProposalSource::Bookmark(bookmark) => {
            if *bookmark == to_bookmark {
                return Err(ApiError::bad_request(
                    "bad_source",
                    format!("bookmark {bookmark} cannot propose changes to itself"),
                ));
            }
            let head = bookmark_head(&view, bookmark)?;
            let active = rows::active(&state.db, &target.row.id)
                .await
                .map_err(db_err)?;
            if let Some(existing) = active.iter().find(|row| {
                row.proposal.source_kind == ProposalSourceKind::Bookmark
                    && row.proposal.source_ref == *bookmark
            }) {
                return Err(ApiError::conflict(
                    "proposal_exists",
                    format!("proposal #{} already proposes {bookmark}", existing.number),
                ));
            }
            let snapshot = state.registry.snapshot(path, None).await?;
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
            let head = hex::decode(&source.head_commit_id)
                .ok()
                .filter(|bytes| bytes.len() == project.id_len())
                .map(Bytes::from)
                .ok_or_else(|| {
                    ApiError::bad_request(
                        "bad_commit_id",
                        format!("{:?} is not a full commit ID", source.head_commit_id),
                    )
                })?;
            let stack = overlay_stack(&project, &source.packs, &base, &head).await?;
            (
                ProposalSourceKind::Anonymous,
                None,
                stack,
                source.packs.clone(),
            )
        }
    };
    if stack.is_empty() {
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
        &target,
        NewRows {
            name,
            body: input.body,
            draft: input.draft,
            source_kind,
            bookmark,
            to_bookmark,
            cuts,
            issues,
        },
    )
    .await?;
    let actor = if source_kind == ProposalSourceKind::Anonymous {
        let head = stack.head().as_bytes().to_vec();
        let published = publish_ref(
            state,
            &project,
            &proposal.source_ref,
            None,
            Some(Bytes::from(head)),
            packs,
            format!("open proposal #{number}"),
        )
        .await;
        match published {
            Ok(seq) => Some((seq, caller.id.clone())),
            Err(err) => {
                let txn = state.db.begin().await.map_err(db_err)?;
                rows::delete(&txn, &proposal).await.map_err(db_err)?;
                txn.commit().await.map_err(db_err)?;
                return Err(err);
            }
        }
    } else {
        Some((project.current_op().seq, caller.id.clone()))
    };
    tracing::info!(project = %path, number, user = %caller.id, "opened proposal");
    index(state, &project, actor).await;
    detail(state, caller, path, number).await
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
/// when another create took it; gives the proposal and its number.
async fn insert(
    state: &AppState,
    caller: &user::Model,
    target: &Target,
    rows: NewRows,
) -> ApiResult<(proposal::Model, i32)> {
    for attempt in 1..=CREATE_ATTEMPTS {
        let result: Result<(proposal::Model, i32), DbErr> = async {
            let now = Utc::now();
            let txn = state.db.begin().await?;
            let number = next_work_item_scoped_id(&txn, &target.row.id).await?;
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
            for issue_id in &rows.issues {
                proposal_issue::ActiveModel {
                    proposal_id: Set(proposal_id.clone()),
                    issue_id: Set(issue_id.clone()),
                    created_at: Set(now),
                }
                .insert(&txn)
                .await?;
            }
            txn.commit().await?;
            Ok((proposal, number))
        }
        .await;
        match result {
            Ok(created) => return Ok(created),
            Err(err) if is_unique_violation(&err) && attempt < CREATE_ATTEMPTS => {
                tracing::info!(project = target.row.path, "scoped number taken; retrying");
            }
            Err(err) => return Err(db_err(err)),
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
    let target = target(state, path).await?;
    let reopened = {
        let _guard = indexer::lock(&target.row.id).await;
        let row = find(state, &target, number).await?;
        authorize(state, &target, &row, caller).await?;
        ensure_mutable(&row, false)?;
        let proposal = &row.proposal;
        let now = Utc::now();
        let mut edit = proposal::ActiveModel {
            id: Unchanged(proposal.id.clone()),
            updated_at: Set(now),
            ..Default::default()
        };
        if let Some(new_title) = &patch.title {
            edit.name = Set(title(new_title)?);
        }
        if let Some(body) = patch.body {
            edit.body = Set(body);
        }
        let mut transition = None;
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
                edit.last_op_seq = Set(Some(i64::try_from(seq).unwrap_or(i64::MAX)));
                transition = Some((proposal.state, ProposalState::Closed, Some(seq)));
            }
            Some(to) if proposal.state == ProposalState::Closed => {
                let seq = reopen_ref(state, &target, &row).await?;
                edit.state = Set(to);
                edit.closed_at = Set(None);
                edit.last_op_seq = Set(None);
                transition = Some((proposal.state, to, seq));
            }
            Some(to) => {
                edit.state = Set(to);
                transition = Some((proposal.state, to, None));
            }
        }
        let txn = state.db.begin().await.map_err(db_err)?;
        edit.update(&txn).await.map_err(db_err)?;
        if let Some((from, to, seq)) = transition {
            let payload = json!({ "from": from.as_str(), "to": to.as_str(), "op_seq": seq });
            rows::event(
                &txn,
                &proposal.id,
                Some(caller.id.clone()),
                ProposalEventKind::StateChanged,
                payload,
            )
            .await
            .map_err(db_err)?;
        }
        txn.commit().await.map_err(db_err)?;
        matches!(transition, Some((ProposalState::Closed, _, _)))
    };
    if reopened {
        index(state, &target.project, None).await;
    }
    detail(state, caller, path, number).await
}

/// Deletes an anonymous proposal's `pr-N` (if present); gives the operation that closes it (the
/// current one when nothing was published).
async fn close_ref(state: &AppState, target: &Target, row: &Row) -> ApiResult<u64> {
    let project = &target.project;
    let proposal = &row.proposal;
    if proposal.source_kind == ProposalSourceKind::Anonymous
        && let Some(current) = rows::view_target(
            &project.current_view(),
            pb::RefKind::Proposal,
            &proposal.source_ref,
        )
    {
        return publish_ref(
            state,
            project,
            &proposal.source_ref,
            Some(current.clone()),
            None,
            Vec::new(),
            format!("close proposal #{}", row.number),
        )
        .await;
    }
    Ok(project.current_op().seq)
}

/// Checks that a closed proposal can reopen, and recreates an anonymous proposal's `pr-N` at the
/// latest revision's head (pinned when it closed); gives that operation.
async fn reopen_ref(state: &AppState, target: &Target, row: &Row) -> ApiResult<Option<u64>> {
    let project = &target.project;
    let proposal = &row.proposal;
    let view = project.current_view();
    if proposal.source_kind == ProposalSourceKind::Bookmark {
        bookmark_head(&view, &proposal.source_ref)?;
        let active = rows::active(&state.db, &target.row.id)
            .await
            .map_err(db_err)?;
        if let Some(existing) = active.iter().find(|other| {
            other.proposal.source_kind == ProposalSourceKind::Bookmark
                && other.proposal.source_ref == proposal.source_ref
        }) {
            return Err(ApiError::conflict(
                "proposal_exists",
                format!(
                    "proposal #{} already proposes {}",
                    existing.number, proposal.source_ref
                ),
            ));
        }
        return Ok(None);
    }
    let latest = rows::latest_revision(&state.db, &proposal.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::conflict(
                "stale_state",
                format!("proposal #{} has no revision to reopen at", row.number),
            )
        })?;
    let head = Bytes::from(commit_id(&latest.head_commit_id)?.as_bytes().to_vec());
    let current = rows::view_target(&view, pb::RefKind::Proposal, &proposal.source_ref);
    if current.and_then(pb::RefTarget::as_normal) == Some(&head) {
        return Ok(None);
    }
    let seq = publish_ref(
        state,
        project,
        &proposal.source_ref,
        current.cloned(),
        Some(head),
        Vec::new(),
        format!("reopen proposal #{}", row.number),
    )
    .await?;
    Ok(Some(seq))
}

/// The current stack of a draft or open proposal, for cut edits.
async fn current_stack(
    state: &AppState,
    target: &Target,
    proposal: &proposal::Model,
) -> ApiResult<Stack> {
    let view = target.project.current_view();
    let base = rows::view_target(&view, pb::RefKind::Bookmark, &proposal.to_bookmark)
        .and_then(pb::RefTarget::as_normal)
        .ok_or_else(|| {
            ApiError::conflict(
                "target_missing",
                format!(
                    "target bookmark {} is missing or conflicted",
                    proposal.to_bookmark
                ),
            )
        })?;
    let head = rows::view_target(&view, rows::source_kind(proposal), &proposal.source_ref)
        .and_then(pb::RefTarget::as_normal)
        .ok_or_else(|| {
            ApiError::conflict(
                "source_missing",
                format!("source {} is missing or conflicted", proposal.source_ref),
            )
        })?;
    let snapshot = state.registry.snapshot(&target.project.key, None).await?;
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
    let target = target(state, path).await?;
    {
        let _guard = indexer::lock(&target.row.id).await;
        let row = find(state, &target, number).await?;
        authorize(state, &target, &row, caller).await?;
        ensure_mutable(&row, true)?;
        let proposal = &row.proposal;
        let groups = rows::groups(&state.db, &proposal.id)
            .await
            .map_err(db_err)?;
        let cut = |id: &ChangeId| {
            let hex = id.reverse_hex();
            rows::cut_rows(&groups).find(|group| group.boundary_change_id.as_deref() == Some(&hex))
        };
        let unchanged = match &replaces {
            Some(old) => *old == change,
            None => cut(&change).is_some(),
        };
        if !unchanged {
            let moved = match &replaces {
                Some(old) => Some(cut(old).ok_or_else(|| {
                    ApiError::not_found(
                        "cut_not_found",
                        format!("{} is not a cut point of #{number}", old.reverse_hex()),
                    )
                })?),
                None => None,
            };
            if cut(&change).is_some() {
                return Err(bad_cut(&change, CutProblem::Duplicate));
            }
            let stack = current_stack(state, &target, proposal).await?;
            stack
                .cut_index(&change)
                .map_err(|problem| bad_cut(&change, problem))?;
            let now = Utc::now();
            let txn = state.db.begin().await.map_err(db_err)?;
            let (kind, payload) = match moved {
                Some(group) => {
                    proposal_merge_group::ActiveModel {
                        id: Unchanged(group.id.clone()),
                        boundary_change_id: Set(Some(change.reverse_hex())),
                        updated_at: Set(now),
                        ..Default::default()
                    }
                    .update(&txn)
                    .await
                    .map_err(db_err)?;
                    let payload = json!({
                        "from": group.boundary_change_id,
                        "to": change.reverse_hex(),
                    });
                    (ProposalEventKind::CutMoved, payload)
                }
                None => {
                    group_row(&proposal.id, Some(change.reverse_hex()), now)
                        .insert(&txn)
                        .await
                        .map_err(db_err)?;
                    (
                        ProposalEventKind::CutAdded,
                        json!({ "change_id": change.reverse_hex() }),
                    )
                }
            };
            touch(&txn, &proposal.id, now).await?;
            rows::event(&txn, &proposal.id, Some(caller.id.clone()), kind, payload)
                .await
                .map_err(db_err)?;
            txn.commit().await.map_err(db_err)?;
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
    let target = target(state, path).await?;
    {
        let _guard = indexer::lock(&target.row.id).await;
        let row = find(state, &target, number).await?;
        authorize(state, &target, &row, caller).await?;
        ensure_mutable(&row, true)?;
        let proposal = &row.proposal;
        let groups = rows::groups(&state.db, &proposal.id)
            .await
            .map_err(db_err)?;
        let hex = change.reverse_hex();
        let group = rows::cut_rows(&groups)
            .find(|group| group.boundary_change_id.as_deref() == Some(&hex))
            .ok_or_else(|| {
                ApiError::not_found(
                    "cut_not_found",
                    format!("{hex} is not a cut point of #{number}"),
                )
            })?;
        let txn = state.db.begin().await.map_err(db_err)?;
        proposal_merge_group::Entity::delete_by_id(group.id.clone())
            .exec(&txn)
            .await
            .map_err(db_err)?;
        touch(&txn, &proposal.id, Utc::now()).await?;
        rows::event(
            &txn,
            &proposal.id,
            Some(caller.id.clone()),
            ProposalEventKind::CutRemoved,
            json!({ "change_id": hex }),
        )
        .await
        .map_err(db_err)?;
        txn.commit().await.map_err(db_err)?;
    }
    detail(state, caller, path, number).await
}

async fn touch<C: sea_orm::ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    now: chrono::DateTime<Utc>,
) -> ApiResult<()> {
    proposal::ActiveModel {
        id: Unchanged(proposal_id.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .update(db)
    .await
    .map_err(db_err)?;
    Ok(())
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

/// The reviews of a proposal, as [`stack::approvals`] reads them.
async fn reviews(
    state: &AppState,
    proposal_id: &ProposalId,
) -> ApiResult<Vec<stack::Review<UserId, (chrono::DateTime<Utc>, ProposalReviewId)>>> {
    let found = proposal_review::Entity::find()
        .filter(proposal_review::Column::ProposalId.eq(proposal_id.clone()))
        .all(&state.db)
        .await
        .map_err(db_err)?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<ProposalReviewId> = found.iter().map(|review| review.id.clone()).collect();
    let mut commits: HashMap<ProposalReviewId, HashMap<ChangeId, CommitId>> = HashMap::new();
    for row in proposal_review_commit::Entity::find()
        .filter(proposal_review_commit::Column::ReviewId.is_in(ids))
        .all(&state.db)
        .await
        .map_err(db_err)?
    {
        if let (Some(change), Some(commit)) = (
            ChangeId::try_from_reverse_hex(&row.change_id),
            CommitId::try_from_hex(&row.commit_id),
        ) {
            commits
                .entry(row.review_id)
                .or_default()
                .insert(change, commit);
        }
    }
    Ok(found
        .into_iter()
        .map(|review| stack::Review {
            user: review.user_id,
            commits: commits.remove(&review.id).unwrap_or_default(),
            order: (review.created_at, review.id),
            state: review.state,
        })
        .collect())
}

/// Evaluates a proposal against the current view (see [`GateError`] for what can be missing).
pub(super) async fn evaluate(
    state: &AppState,
    snapshot: &Snapshot,
    view: &pb::View,
    project_row: &project::Model,
    row: &Row,
    latest: Option<&proposal_revision::Model>,
    groups: &[proposal_merge_group::Model],
    role: Option<ProjectRole>,
) -> ApiResult<Evaluation> {
    let proposal = &row.proposal;
    let active = row.is_active();
    let live = |kind, name: &str| {
        rows::view_target(view, kind, name)
            .and_then(pb::RefTarget::as_normal)
            .map(|id| to_hex(id))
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
    let stack = match (&head, &base) {
        (Some(head), Some(base)) => {
            match stack::load(snapshot, &commit_id(base)?, &commit_id(head)?).await {
                Ok(stack) => Some(stack),
                Err(err) if matches!(err.code, "object_not_found" | "stack_too_large") => {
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
    let cuts: Vec<ChangeId> = rows::cut_rows(groups)
        .filter_map(|group| ChangeId::try_from_reverse_hex(group.boundary_change_id.as_deref()?))
        .collect();
    let partition = stack.as_ref().map(|stack| stack.partition(&cuts));
    let mut approvals = Vec::new();
    let mut gates = Vec::new();
    if let (Some(stack), Some(partition)) = (&stack, &partition) {
        let reviews = reviews(state, &proposal.id).await?;
        approvals = stack::approvals(stack, &partition.groups, &reviews)
            .into_iter()
            .map(|users| {
                users
                    .into_iter()
                    .filter(|user| *user != proposal.author_id)
                    .collect::<Vec<_>>()
            })
            .collect();
        if active && gate_error.is_none() {
            let statuses: Vec<GroupStatus> = partition
                .groups
                .iter()
                .zip(&approvals)
                .map(|(group, approvers)| GroupStatus {
                    draft: proposal.state == ProposalState::Draft
                        || row_of(groups, group)
                            .is_some_and(|row| row.state == ProposalGroupState::Draft),
                    approvals: approvers.len(),
                })
                .collect();
            gates = stack::gates(
                stack,
                &partition.groups,
                &statuses,
                &MergeSettings::of(project_row),
                role,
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

/// Usernames by user ID.
async fn usernames(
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
        .await
        .map_err(db_err)?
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
        .await
        .map_err(db_err)?;
    if links.is_empty() {
        return Ok(HashMap::new());
    }
    let issue_ids: BTreeSet<IssueId> = links.iter().map(|link| link.issue_id.clone()).collect();
    let issues: HashMap<IssueId, (i64, issue::Model)> = issue::Entity::find()
        .find_also_related(work_item::Entity)
        .filter(issue::Column::Id.is_in(issue_ids))
        .all(&state.db)
        .await
        .map_err(db_err)?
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

fn summary(
    row: &Row,
    author: &HashMap<UserId, String>,
    latest: Option<&proposal_revision::Model>,
    groups: &[proposal_merge_group::Model],
    evaluation: &Evaluation,
    closes: &[(i64, issue::Model)],
) -> ProposalSummary {
    let proposal = &row.proposal;
    let merged_groups = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .count();
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    ProposalSummary {
        id: proposal.id.to_string(),
        number: i64::from(row.number),
        title: proposal.name.clone(),
        state: proposal.state,
        source_kind: proposal.source_kind,
        source_ref: proposal.source_ref.clone(),
        to_bookmark: proposal.to_bookmark.clone(),
        author: author.get(&proposal.author_id).cloned().unwrap_or_default(),
        head_commit_id: evaluation.head.clone(),
        head_change_id: evaluation
            .stack
            .as_ref()
            .and_then(|stack| stack.commits().last())
            .map(|commit| commit.change_id.reverse_hex()),
        base_commit_id: evaluation.base.clone(),
        revision: latest.map(|revision| i64::from(revision.version)),
        change_count: evaluation.stack.as_ref().map(|stack| count(stack.len())),
        group_count: count(merged_groups + evaluation.unmerged_groups(row, groups)),
        merged_groups: count(merged_groups),
        next_group_mergeable: evaluation
            .gates
            .first()
            .is_some_and(|gates| gates.mergeable),
        gate_error: evaluation.gate_error,
        closes: closes.iter().map(|(number, _)| *number).collect(),
        created_at: proposal.created_at,
        updated_at: proposal.updated_at,
        merged_at: proposal.merged_at,
        closed_at: proposal.closed_at,
    }
}

/// A page of the proposals of the project at `path`, most recently updated first.
pub async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    filter: ProposalFilter,
) -> ApiResult<ProposalPage> {
    let target = target(state, path).await?;
    let limit = filter
        .limit
        .unwrap_or(DEFAULT_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let mut query = proposal::Entity::find()
        .find_also_related(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(target.row.id.clone()));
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
            .await
            .map_err(db_err)?;
        let Some(author) = found else {
            return Ok(ProposalPage {
                proposals: Vec::new(),
                more: false,
            });
        };
        query = query.filter(proposal::Column::AuthorId.eq(author.id));
    }
    let mut found: Vec<Row> = query
        .order_by_desc(proposal::Column::UpdatedAt)
        .order_by_desc(work_item::Column::ScopedId)
        .offset(filter.offset)
        .limit(limit + 1)
        .all(&state.db)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter_map(|(proposal, item)| {
            Some(Row {
                proposal,
                number: item?.scoped_id,
            })
        })
        .collect();
    let more = found.len() as u64 > limit;
    found.truncate(usize::try_from(limit).unwrap_or(usize::MAX));
    let role = role(state, &target.row, caller).await?;
    let authors = usernames(
        state,
        found.iter().map(|row| row.proposal.author_id.clone()),
    )
    .await?;
    let mut issues = linked_issues(
        state,
        found.iter().map(|row| row.proposal.id.clone()).collect(),
    )
    .await?;
    let snapshot = state.registry.snapshot(path, None).await?;
    let view = target.project.current_view();
    let mut proposals = Vec::with_capacity(found.len());
    for row in &found {
        let latest = rows::latest_revision(&state.db, &row.proposal.id)
            .await
            .map_err(db_err)?;
        let groups = rows::groups(&state.db, &row.proposal.id)
            .await
            .map_err(db_err)?;
        let evaluation = evaluate(
            state,
            &snapshot,
            &view,
            &target.row,
            row,
            latest.as_ref(),
            &groups,
            role,
        )
        .await?;
        let closes = issues.remove(&row.proposal.id).unwrap_or_default();
        proposals.push(summary(
            row,
            &authors,
            latest.as_ref(),
            &groups,
            &evaluation,
            &closes,
        ));
    }
    Ok(ProposalPage { proposals, more })
}

/// The first line of a description.
fn first_line(description: &str) -> String {
    description.lines().next().unwrap_or_default().to_owned()
}

/// Proposal `#number` of the project at `path`, as `caller` sees it.
pub async fn detail(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalDetail> {
    let target = target(state, path).await?;
    let row = find(state, &target, number).await?;
    let proposal = &row.proposal;
    let role = role(state, &target.row, caller).await?;
    let can_edit = proposal.author_id == caller.id
        || can_maintain(&state.db, &target.row.id, caller)
            .await
            .map_err(db_err)?;
    let latest = rows::latest_revision(&state.db, &proposal.id)
        .await
        .map_err(db_err)?;
    let groups = rows::groups(&state.db, &proposal.id)
        .await
        .map_err(db_err)?;
    let snapshot = state.registry.snapshot(path, None).await?;
    let view = target.project.current_view();
    let evaluation = evaluate(
        state,
        &snapshot,
        &view,
        &target.row,
        &row,
        latest.as_ref(),
        &groups,
        role,
    )
    .await?;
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

    let commits = match &evaluation.stack {
        Some(stack) => {
            let ids: Vec<CommitId> = stack
                .commits()
                .iter()
                .map(|commit| commit.commit_id.clone())
                .collect();
            let descriptions = snapshot
                .with_repo(move |repo| {
                    ids.iter()
                        .map(|id| {
                            futures::executor::block_on(repo.store().get_commit_async(id))
                                .map(|commit| first_line(commit.description()))
                                .unwrap_or_default()
                        })
                        .collect::<Vec<_>>()
                })
                .await?;
            stack
                .commits()
                .iter()
                .zip(descriptions)
                .map(|(commit, description)| ProposalCommit {
                    commit_id: commit.commit_id.hex(),
                    change_id: commit.change_id.reverse_hex(),
                    change_id_hex: commit.change_id.hex(),
                    description,
                    conflicted: commit.conflicted,
                    signed: commit.signed,
                })
                .collect()
        }
        None => Vec::new(),
    };

    let name_of = |id: &UserId| names.get(id).cloned();
    let mut merged: Vec<&proposal_merge_group::Model> = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .collect();
    merged.sort_by_key(|group| group.merge_order);
    let mut group_views: Vec<ProposalGroup> = merged
        .into_iter()
        .map(|group| ProposalGroup {
            id: group.id.to_string(),
            title: group.title.clone(),
            state: group.state,
            boundary_change_id: group.boundary_change_id.clone(),
            change_ids: group
                .merged_change_ids
                .as_ref()
                .and_then(|ids| serde_json::from_value(ids.clone()).ok())
                .unwrap_or_default(),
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
    let unmerged = |id: String,
                    title: Option<String>,
                    state: ProposalGroupState,
                    boundary_change_id: Option<String>| ProposalGroup {
        id,
        title,
        state,
        boundary_change_id,
        change_ids: Vec::new(),
        tip_commit_id: None,
        approved_by: Vec::new(),
        gates: None,
        merge_order: None,
        merge_strategy: None,
        merged_by: None,
        merged_base_commit_id: None,
        merged_head_commit_id: None,
        merged_at: None,
    };
    let mut cut_issues = Vec::new();
    match (&evaluation.stack, &evaluation.partition) {
        (Some(stack), Some(partition)) => {
            for (index, group) in partition.groups.iter().enumerate() {
                let found = row_of(&groups, group);
                let mut view = unmerged(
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
                unmerged(
                    group.id.to_string(),
                    group.title.clone(),
                    group.state,
                    group.boundary_change_id.clone(),
                )
            }));
        }
        _ => {}
    }

    let latest_revision = latest.as_ref().map(|revision| ProposalRevisionView {
        version: i64::from(revision.version),
        op_seq: revision.op_seq,
        head_commit_id: revision.head_commit_id.clone(),
        base_commit_id: revision.base_commit_id.clone(),
        trigger: revision.trigger,
        actor: revision.actor_id.as_ref().and_then(name_of),
        created_at: revision.created_at,
    });
    Ok(ProposalDetail {
        proposal: summary(&row, &names, latest.as_ref(), &groups, &evaluation, &issues),
        body: proposal.body.clone(),
        issues: issues
            .iter()
            .map(|(number, issue)| LinkedIssue {
                number: *number,
                title: issue.name.clone(),
                state: issue.state,
            })
            .collect(),
        latest_revision,
        commits,
        groups: group_views,
        cut_issues,
        can_edit,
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
pub(super) async fn current(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<Current> {
    let target = target(state, path).await?;
    let row = find(state, &target, number).await?;
    let role = role(state, &target.row, caller).await?;
    let latest = rows::latest_revision(&state.db, &row.proposal.id)
        .await
        .map_err(db_err)?;
    let groups = rows::groups(&state.db, &row.proposal.id)
        .await
        .map_err(db_err)?;
    let snapshot = state.registry.snapshot(path, None).await?;
    let view = target.project.current_view();
    let evaluation = evaluate(
        state,
        &snapshot,
        &view,
        &target.row,
        &row,
        latest.as_ref(),
        &groups,
        role,
    )
    .await?;
    Ok(Current {
        row,
        groups,
        snapshot,
        stack: evaluation.stack,
        partition: evaluation.partition,
    })
}

/// The unmerged group row of `group` among `groups` (see [`row_of`]).
pub(super) fn unmerged_row<'a>(
    groups: &'a [proposal_merge_group::Model],
    group: &stack::Group,
) -> Option<&'a proposal_merge_group::Model> {
    row_of(groups, group)
}

/// Proposal `#number` of the project at `path`, without its stack.
pub(super) async fn find_row(state: &AppState, path: &ProjectPath, number: i32) -> ApiResult<Row> {
    let target = target(state, path).await?;
    find(state, &target, number).await
}
