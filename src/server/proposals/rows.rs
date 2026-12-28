//! Database reads and ref lookups shared by the proposal lifecycle ([`super::service`]), the
//! operation-log indexer ([`super::indexer`]), and push access ([`super::access`]).

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait, ConnectionTrait,
    DbErr, EntityTrait, JoinType, QueryFilter, QueryOrder, QuerySelect, RelationTrait as _,
    SelectTwo,
};
use shelter_proto::pb;

use super::stack::Stack;
use crate::server::entities::{
    proposal, proposal_event, proposal_issue, proposal_merge_group, proposal_revision, work_item,
};
use crate::server::enums::{
    ProposalEventKind, ProposalGroupState, ProposalSourceKind, ProposalState,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::typeid::{IssueId, ProjectId, ProposalEventId, ProposalId, UserId};

/// The states of a proposal that can still change: its revisions are indexed and its source ref
/// is guarded by pushes.
pub const ACTIVE: [ProposalState; 2] = [ProposalState::Draft, ProposalState::Open];

/// A proposal with its project-scoped number (`#N`, `work_items.scoped_id`).
#[derive(Clone, Debug)]
pub struct Row {
    pub proposal: proposal::Model,
    pub number: i32,
}

impl Row {
    pub fn is_active(&self) -> bool {
        ACTIVE.contains(&self.proposal.state)
    }

    /// Whether the proposal's source is the bookmark `bookmark`.
    pub fn proposes_bookmark(&self, bookmark: &str) -> bool {
        self.proposal.source_kind == ProposalSourceKind::Bookmark
            && self.proposal.source_ref == bookmark
    }
}

/// The database ID of a stored project (the same UUID as its storage ID).
pub fn project_id(project: &Project) -> ProjectId {
    ProjectId::from_uuid(project.id.uuid())
}

/// The proposals of a project.
fn of_project(project_id: &ProjectId) -> SelectTwo<proposal::Entity, work_item::Entity> {
    proposal::Entity::find()
        .find_also_related(work_item::Entity)
        .filter(work_item::Column::ProjectId.eq(project_id.clone()))
}

/// The rows of `query`, by ascending number.
async fn read<C: ConnectionTrait>(
    db: &C,
    query: SelectTwo<proposal::Entity, work_item::Entity>,
) -> Result<Vec<Row>, DbErr> {
    let found = query.order_by_asc(work_item::Column::ScopedId).all(db);
    Ok(rows(found.await?))
}

fn rows(found: Vec<(proposal::Model, Option<work_item::Model>)>) -> Vec<Row> {
    found
        .into_iter()
        .filter_map(|(proposal, item)| {
            item.map(|item| Row {
                proposal,
                number: item.scoped_id,
            })
        })
        .collect()
}

/// The draft and open proposals of a project, oldest first.
pub async fn active<C: ConnectionTrait>(db: &C, project_id: &ProjectId) -> Result<Vec<Row>, DbErr> {
    let active = proposal::Column::State.is_in(ACTIVE);
    read(db, of_project(project_id).filter(active)).await
}

/// The `limit` newest anonymous proposals of a project that `author` opened to the bookmark `to`, in
/// any state, each with the commit that it was opened with. Newest first.
pub async fn opened<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    author: &UserId,
    to: &str,
    limit: u64,
) -> Result<Vec<(Row, String)>, DbErr> {
    let found = of_project(project_id)
        .filter(proposal::Column::AuthorId.eq(author.clone()))
        .filter(proposal::Column::ToBookmark.eq(to))
        .filter(proposal::Column::SourceKind.eq(ProposalSourceKind::Anonymous))
        .order_by_desc(work_item::Column::ScopedId)
        .limit(limit)
        .all(db)
        .await?;
    let rows = rows(found);
    let ids = rows.iter().map(|row| row.proposal.id.clone());
    let revisions = proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.is_in(ids))
        .filter(proposal_revision::Column::Version.eq(1))
        .all(db)
        .await?;
    let mut heads: HashMap<_, _> = revisions
        .into_iter()
        .map(|revision| (revision.proposal_id, revision.head_commit_id))
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|row| heads.remove(&row.proposal.id).map(|head| (row, head)))
        .collect())
}

/// The commits that merged proposals put on their bookmarks in a project, as the bookmark before
/// and after each merge group landed. Oldest first.
pub async fn merges<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
) -> Result<Vec<(CommitId, CommitId)>, DbErr> {
    let found: Vec<(Option<String>, Option<String>)> = proposal_merge_group::Entity::find()
        .select_only()
        .column(proposal_merge_group::Column::MergedBaseCommitId)
        .column(proposal_merge_group::Column::MergedHeadCommitId)
        .join(
            JoinType::InnerJoin,
            proposal_merge_group::Relation::Proposal.def(),
        )
        .join(JoinType::InnerJoin, proposal::Relation::WorkItem.def())
        .filter(work_item::Column::ProjectId.eq(project_id.clone()))
        .filter(proposal_merge_group::Column::MergedOpSeq.is_not_null())
        .order_by_asc(proposal_merge_group::Column::MergedOpSeq)
        .order_by_asc(proposal_merge_group::Column::MergeOrder)
        .into_tuple()
        .all(db)
        .await?;
    let id = |id: Option<String>| id.as_deref().and_then(CommitId::try_from_hex);
    Ok(found
        .into_iter()
        .filter_map(|(base, head)| id(base).zip(id(head)))
        .collect())
}

/// The proposals of a project that merged in an operation after `after`, oldest first.
pub async fn merged_after<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    after: i64,
) -> Result<Vec<Row>, DbErr> {
    let merged = of_project(project_id)
        .filter(proposal::Column::State.eq(ProposalState::Merged))
        .filter(proposal::Column::LastOpSeq.gt(after));
    read(db, merged).await
}

/// The proposals of a project with a merge intent (`pending_merge`), whatever their state,
/// oldest first.
pub async fn pending<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
) -> Result<Vec<Row>, DbErr> {
    let pending = proposal::Column::PendingMerge.is_not_null();
    read(db, of_project(project_id).filter(pending)).await
}

/// The proposal `#number` of a project.
pub async fn by_number<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    number: i32,
) -> Result<Option<Row>, DbErr> {
    let numbered = work_item::Column::ScopedId.eq(number);
    let found = read(db, of_project(project_id).filter(numbered)).await?;
    Ok(found.into_iter().next())
}

/// The latest revision of a proposal.
pub async fn latest_revision<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
) -> Result<Option<proposal_revision::Model>, DbErr> {
    proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.eq(proposal_id.clone()))
        .order_by_desc(proposal_revision::Column::Version)
        .one(db)
        .await
}

/// The head at which `proposal` merged: that of its last revision before the operation that landed
/// its final group. `None` when it hasn't merged.
pub async fn merged_head<C: ConnectionTrait>(
    db: &C,
    proposal: &proposal::Model,
) -> Result<Option<String>, DbErr> {
    let Some(op_seq) = proposal
        .last_op_seq
        .filter(|_| proposal.state == ProposalState::Merged)
    else {
        return Ok(None);
    };
    let revision = proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.eq(proposal.id.clone()))
        .filter(proposal_revision::Column::OpSeq.lt(op_seq))
        .order_by_desc(proposal_revision::Column::Version)
        .one(db)
        .await?;
    Ok(revision.map(|revision| revision.head_commit_id))
}

/// The revisions of a proposal, oldest first.
pub async fn revisions<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
) -> Result<Vec<proposal_revision::Model>, DbErr> {
    proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.eq(proposal_id.clone()))
        .order_by_asc(proposal_revision::Column::Version)
        .all(db)
        .await
}

/// The merge group rows of a proposal, oldest first.
pub async fn groups<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
) -> Result<Vec<proposal_merge_group::Model>, DbErr> {
    proposal_merge_group::Entity::find()
        .filter(proposal_merge_group::Column::ProposalId.eq(proposal_id.clone()))
        .order_by_asc(proposal_merge_group::Column::CreatedAt)
        .order_by_asc(proposal_merge_group::Column::Id)
        .all(db)
        .await
}

/// The merged groups among `groups`, in merge order.
pub fn merged(groups: &[proposal_merge_group::Model]) -> Vec<&proposal_merge_group::Model> {
    let mut merged: Vec<&proposal_merge_group::Model> = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .collect();
    merged.sort_by_key(|group| group.merge_order);
    merged
}

/// The original change IDs (reverse hex) that a merged group landed, oldest first.
pub fn merged_changes(group: &proposal_merge_group::Model) -> Vec<String> {
    group
        .merged_change_ids
        .as_ref()
        .and_then(|ids| serde_json::from_value(ids.clone()).ok())
        .unwrap_or_default()
}

/// The unmerged cut rows among `groups` (every row with a boundary that has not landed).
pub fn cut_rows(
    groups: &[proposal_merge_group::Model],
) -> impl Iterator<Item = &proposal_merge_group::Model> {
    groups.iter().filter(|group| {
        group.state != ProposalGroupState::Merged && group.boundary_change_id.is_some()
    })
}

/// The boundaries of the unmerged groups whose rows among `groups` are drafts.
pub fn drafts(groups: &[proposal_merge_group::Model]) -> HashSet<Option<ChangeId>> {
    groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Draft)
        .map(|group| group.boundary_change_id.as_deref().and_then(change_id))
        .collect()
}

/// The states of the groups that the `cuts` make of the stack `after`, by their boundary, given the
/// stack `before` with the rows `groups`, for [`set_drafts`]. Whatever moves the cuts, changes of a
/// draft group stay in one until someone marks it ready, and a group that only has commits of others
/// is open. One with new or rewritten commits keeps its state and is left out. When a change of a draft
/// group is gone, it may have been squashed into any change below it: groups with a rewritten one of
/// those are drafts too.
pub fn carried_drafts(
    groups: &[proposal_merge_group::Model],
    before: &Stack,
    after: &Stack,
    cuts: &[ChangeId],
) -> Vec<(Option<ChangeId>, ProposalGroupState)> {
    let drafts = drafts(groups);
    if drafts.is_empty() {
        return Vec::new();
    }
    let mut changes = before.draft_changes(&before.partition(&cut_ids(groups)), &drafts);
    changes.extend(before.rewritten_below(after, &changes));
    let known: HashSet<&CommitId> = (before.commits().iter())
        .map(|commit| &commit.commit_id)
        .collect();
    let mut states = Vec::new();
    for group in after.partition(cuts).groups {
        let commits = after.group_commits(&group);
        if after.holds(&group, &changes) {
            states.push((group.boundary, ProposalGroupState::Draft));
        } else if !commits.is_empty() && commits.iter().all(|c| known.contains(&c.commit_id)) {
            states.push((group.boundary, ProposalGroupState::Open));
        }
    }
    states
}

/// The boundaries of [`cut_rows`].
pub fn cut_ids(groups: &[proposal_merge_group::Model]) -> Vec<ChangeId> {
    cut_rows(groups)
        .filter_map(|group| change_id(group.boundary_change_id.as_deref()?))
        .collect()
}

/// Sets the `states` of the unmerged groups of a proposal, by their boundary.
pub async fn set_drafts<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    states: &[(Option<ChangeId>, ProposalGroupState)],
) -> Result<(), DbErr> {
    for (boundary, state) in states {
        let column = proposal_merge_group::Column::BoundaryChangeId;
        proposal_merge_group::Entity::update_many()
            .col_expr(proposal_merge_group::Column::State, Expr::value(*state))
            .filter(proposal_merge_group::Column::ProposalId.eq(proposal_id.clone()))
            .filter(proposal_merge_group::Column::State.ne(ProposalGroupState::Merged))
            .filter(proposal_merge_group::Column::State.ne(*state))
            .filter(match boundary {
                Some(boundary) => column.eq(boundary.reverse_hex()),
                None => column.is_null(),
            })
            .exec(db)
            .await?;
    }
    Ok(())
}

/// Moves a proposal's `updated_at` to `now`.
pub async fn touch<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    proposal::ActiveModel {
        id: Unchanged(proposal_id.clone()),
        updated_at: Set(now),
        ..Default::default()
    }
    .update(db)
    .await?;
    Ok(())
}

/// A hex commit ID stored in a proposal row.
pub fn commit_id(hex: &str) -> ApiResult<CommitId> {
    CommitId::try_from_hex(hex)
        .ok_or_else(|| ApiError::internal(format!("bad commit ID {hex:?} in a proposal row")))
}

/// A full change ID in jj's reverse hex.
pub fn change_id(text: &str) -> Option<ChangeId> {
    ChangeId::try_from_reverse_hex(text).filter(|id| !id.as_bytes().is_empty())
}

/// The target of the ref `name` of `kind` in `view`.
pub fn view_target<'a>(
    view: &'a pb::View,
    kind: pb::RefKind,
    name: &str,
) -> Option<&'a pb::RefTarget> {
    let refs = match kind {
        pb::RefKind::Bookmark => &view.bookmarks,
        pb::RefKind::Tag => &view.tags,
        pb::RefKind::Proposal => &view.proposals,
    };
    shelter_proto::refs::find_ref(refs, name).and_then(|found| found.target.as_ref())
}

/// The commit of the ref `name` of `kind` in `view`; `None` if it is missing or conflicted.
pub fn ref_commit(view: &pb::View, kind: pb::RefKind, name: &str) -> Option<CommitId> {
    let id = view_target(view, kind, name)?.as_normal()?;
    Some(CommitId::new(id.to_vec()))
}

pub fn id_bytes(id: &CommitId) -> Bytes {
    Bytes::copy_from_slice(id.as_bytes())
}

/// The target of a ref that is at the commit `id`.
pub fn normal(id: &CommitId) -> pb::RefTarget {
    pb::RefTarget::normal(id_bytes(id))
}

/// The update of the ref `name` from `expected` to the commit `new`; `None` is no ref.
pub fn ref_update(
    kind: pb::RefKind,
    name: &str,
    expected: Option<pb::RefTarget>,
    new: Option<&CommitId>,
) -> (pb::RefKind, pb::RefUpdate) {
    let update = pb::RefUpdate {
        name: name.to_owned(),
        expected,
        new_target: new.map(normal),
        force: false,
    };
    (kind, update)
}

/// The kind of ref a proposal source of `kind` names.
pub fn ref_kind(kind: ProposalSourceKind) -> pb::RefKind {
    match kind {
        ProposalSourceKind::Bookmark => pb::RefKind::Bookmark,
        ProposalSourceKind::Anonymous => pb::RefKind::Proposal,
    }
}

/// The kind of ref a proposal's `source_ref` names.
pub fn source_kind(proposal: &proposal::Model) -> pb::RefKind {
    ref_kind(proposal.source_kind)
}

/// Links proposal `proposal_id` to `issues`, keeping the links it already has.
pub async fn link_issues<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    issues: &[IssueId],
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    proposal_issue::Entity::insert_many(issues.iter().map(|issue_id| {
        proposal_issue::ActiveModel {
            proposal_id: Set(proposal_id.clone()),
            issue_id: Set(issue_id.clone()),
            created_at: Set(now),
        }
    }))
    .on_conflict_do_nothing()
    .exec(db)
    .await?;
    Ok(())
}

/// Replaces the issues proposal `proposal_id` closes with `issues`; a link it keeps keeps its
/// `created_at`.
pub async fn set_linked_issues<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    issues: &[IssueId],
    now: DateTime<Utc>,
) -> Result<(), DbErr> {
    proposal_issue::Entity::delete_many()
        .filter(proposal_issue::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_issue::Column::IssueId.is_not_in(issues.iter().cloned()))
        .exec(db)
        .await?;
    link_issues(db, proposal_id, issues, now).await
}

/// Appends an event to a proposal's activity timeline.
pub async fn event<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    actor: Option<UserId>,
    kind: ProposalEventKind,
    payload: serde_json::Value,
) -> Result<(), DbErr> {
    proposal_event::ActiveModel {
        id: Set(ProposalEventId::new()),
        proposal_id: Set(proposal_id.clone()),
        actor_id: Set(actor),
        kind: Set(kind),
        payload: Set(Some(payload)),
        created_at: Set(Utc::now()),
    }
    .insert(db)
    .await?;
    Ok(())
}

/// Deletes a proposal through its work item; its groups, revisions, events, and links cascade.
pub async fn delete<C: ConnectionTrait>(db: &C, proposal: &proposal::Model) -> Result<(), DbErr> {
    work_item::Entity::delete_by_id(proposal.work_item_id.clone())
        .exec(db)
        .await?;
    Ok(())
}
