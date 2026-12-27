//! Review data of proposals: reviews, per-file `Viewed` marks, per-change
//! `Mark change reviewed` progress, and the activity timeline. The REST API
//! ([`crate::server::rest`]) and the Treat RPCs ([`super::rpc`]) call these.
//!
//! - A review ([`submit`]) by any signed-in user records `proposal_reviews` at the current
//!   operation and one `proposal_review_commits` row per `(change_id, commit_id)` it covers: the
//!   commits of the unmerged group `scope.group_id`, or of the whole unmerged stack. The
//!   author may only comment (`403 not_allowed`); a merged or closed proposal takes no verdict
//!   (`409 proposal_merged` / `proposal_closed`), only comments; a verdict needs a readable stack
//!   (`409 stack_unavailable`). A verdict names the `head_commit_id` its reviewer saw, and fails when
//!   the stack's head is another commit now, and one of a group when that has other commits than
//!   the `commit_ids` they saw (`409 stale_state`). A comment covers no commits. A user has at most
//!   [`MAX_USER_REVIEWS`] reviews of a proposal, which has at most [`MAX_REVIEWS`]
//!   (`409 review_limit`). A text has at most
//!   [`MAX_BODY_BYTES`](super::threads::MAX_BODY_BYTES) (`400 bad_body`), and those of all reviews
//!   together [`MAX_USER_REVIEW_BYTES`] and [`MAX_REVIEW_BYTES`] (`409 review_limit`). The latest
//!   verdict of each user on each change is in `proposal_approvals` ([`record_verdict`]). Submitting holds the project's
//!   [`indexer::lock`](super::indexer::lock) from loading the proposal through the commit, so it
//!   never interleaves with a lifecycle change, a merge's pre-flight, or the indexer. It
//!   attaches the reviewer's pending diff comments of the proposal (`review_id` set,
//!   `is_pending` cleared). A `commented` review needs a body or a pending comment
//!   (`400 empty_review`). Approvals feed the merge gates through [`super::stack::approvals`];
//!   only those of project maintainers ([`can_maintain`]) other than the author count toward
//!   `trunk_merge_approvals_required`, the others are recorded and shown
//!   ([`ProposalReviewView::counts`]).
//! - A `Viewed` mark keys a file of the stack's combined diff (from the merge base of `base` and
//!   `head` to `head`, see [`super::ranges`]) by a content fingerprint stored in
//!   `proposal_file_views.commit_id`: a BLAKE3 hash of the path's tree values (content IDs,
//!   executable bits, conflict terms) on both sides. It stays valid exactly while neither side of
//!   the file in the combined diff changes, so a push rewriting another file and a target that
//!   moves on keep it, and a push changing this file (or rebasing the stack onto another version
//!   of it) drops it. Only a path of the combined diff can be marked (`404 file_not_changed`).
//! - A change marked reviewed stores the change's current commit ID; it stays valid while the
//!   stack holds that commit, so any rewrite or rebase of the change drops it. Only a change of
//!   the stack can be marked (`404 change_not_found`).
//! - Marks need a draft or open proposal. Each mark answers with the caller's
//!   [`ProposalReviewProgress`] (valid marks and totals, as in `2 of 4 reviewed`). The jj work
//!   of a mark (the combined diff) runs before its database transaction, never inside it.
//! - The timeline merges the work item's `thread_comments`, the reviews, `proposal_events`, and
//!   the revisions (`pushed revision V`), and gives a page of them at a time ([`ProposalTimeline`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::MergedTreeValue;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, QueryTrait,
};
use serde::Deserialize;
use serde_json::json;

use super::dto::{GateError, ProposalRevisionView};
use super::rows;
use super::service;
use super::service::Current;
use super::stack::{Stack, StackCommit};
use super::threads;
use crate::AppState;
use crate::server::access;
use crate::server::entities::{
    proposal, proposal_approval, proposal_change_review, proposal_diff_comment,
    proposal_diff_thread, proposal_event, proposal_file_view, proposal_review,
    proposal_review_commit, proposal_revision, thread_comment, user, work_item,
};
use crate::server::enums::{ProposalEventKind, ProposalReviewState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::issues;
use crate::server::num::saturating_i64;
use crate::server::projects::{self, can_maintain};
use crate::server::query::{PAGE_SIZE, statement};
use crate::server::repo::diffs::combined_base_tree;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::merges;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{
    ProposalId, ProposalMergeGroupId, ProposalReviewId, ThreadCommentId, UserId,
};

/// Most reviews of one proposal.
pub const MAX_REVIEWS: u64 = 1_000;
/// Most reviews of one proposal by the same user.
pub const MAX_USER_REVIEWS: u64 = 200;
/// Most bytes of the texts of one proposal's reviews.
pub const MAX_REVIEW_BYTES: i64 = 16 << 20;
/// Most bytes of the texts of one proposal's reviews by the same user.
pub const MAX_USER_REVIEW_BYTES: i64 = 2 << 20;

/// The body of `POST …/proposals/{n}/reviews`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubmitReview {
    pub state: ProposalReviewState,
    pub body: Option<String>,
    /// The unmerged group reviewed; the whole unmerged stack when unset.
    pub scope: Option<ReviewScope>,
    /// The head commit the reviewer saw, which a verdict has to name; the review fails
    /// (`409 stale_state`) when the stack's head is another commit now.
    pub head_commit_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewScope {
    pub group_id: String,
    /// The commits of the group that the reviewer saw, oldest first: a cut may have moved since, so
    /// that the group has others now.
    pub commit_ids: Vec<String>,
}

/// A `(change_id, commit_id)` a review covered.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewedCommit {
    pub change_id: String,
    pub commit_id: String,
}

/// A submitted review.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalReviewView {
    pub id: String,
    /// The reviewer's username.
    pub author: String,
    /// An approval that counts toward the merge gates' `trunk_merge_approvals_required`: by a
    /// project maintainer other than the proposal's author, as of now. Other approvals are
    /// recorded and shown, not counted.
    pub counts: bool,
    pub state: ProposalReviewState,
    pub body: Option<String>,
    /// The operation the reviewer saw.
    pub op_seq: i64,
    /// The latest revision recorded at `op_seq`.
    pub revision: Option<i64>,
    /// The group of a scoped review (none for the whole stack, or once the group row is gone).
    pub group_id: Option<String>,
    /// The commits that a verdict covers, by change ID. Only the list of reviews has them, and the
    /// answer to a new one.
    pub commits: Vec<ReviewedCommit>,
    /// Diff comments the review submitted.
    pub comment_count: i64,
    pub created_at: DateTime<Utc>,
}

/// The caller's `Viewed` and `Mark change reviewed` progress on the current stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProposalReviewProgress {
    /// Paths of the combined diff marked viewed whose content has not changed since.
    pub viewed_files: Vec<String>,
    pub files_viewed: i64,
    /// Paths of the combined diff; `None` when that is too complex
    /// ([`merges`](crate::server::repo::merges)), or without a stack.
    pub file_count: Option<i64>,
    /// Change IDs marked reviewed at their current commit, oldest first.
    pub reviewed_changes: Vec<String>,
    pub changes_reviewed: i64,
    /// Changes of the stack.
    pub change_count: i64,
}

/// What a timeline entry is.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimelineKind {
    Comment,
    Review,
    Event,
    Revision,
}

/// A comment of the proposal's conversation (`thread_comments`).
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineComment {
    pub id: String,
    pub body: String,
    pub updated_at: DateTime<Utc>,
}

/// A lifecycle event (`proposal_events`).
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimelineEvent {
    pub id: String,
    pub kind: ProposalEventKind,
    /// The event's JSON payload as text (its fields depend on `kind`).
    pub payload: Option<String>,
}

/// One entry of the activity timeline: exactly the field `kind` names is set.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalTimelineItem {
    pub kind: TimelineKind,
    pub created_at: DateTime<Utc>,
    /// Username of who wrote, reviewed, acted, or pushed, when known.
    pub actor: Option<String>,
    pub comment: Option<TimelineComment>,
    pub review: Option<ProposalReviewView>,
    pub event: Option<TimelineEvent>,
    pub revision: Option<ProposalRevisionView>,
}

/// A reviewer's latest review of one group, or of the whole stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalReviewer {
    pub username: String,
    pub state: ProposalReviewState,
    pub group_id: Option<String>,
}

/// A page of the activity timeline, as long as one of an issue's replies ([`issues::page_length`]).
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalTimeline {
    /// Oldest first.
    pub items: Vec<ProposalTimelineItem>,
    /// The ID of the last entry of the page before this one, if there is one.
    pub earlier: Option<String>,
    /// There are entries after this page.
    pub later: bool,
    /// The reviewers of all pages, in the order of their first review.
    pub reviewers: Vec<ProposalReviewer>,
}

/// Adds ordinary conversation feedback without submitting pending inline review comments.
pub async fn add_comment(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    body: &str,
) -> ApiResult<()> {
    let body = threads::comment_body(body)?;
    let row = service::find_row(state, path, number).await?;
    let now = Utc::now();
    thread_comment::ActiveModel {
        id: Set(ThreadCommentId::new()),
        work_item_id: Set(row.proposal.work_item_id),
        author_id: Set(caller.id.clone()),
        content: Set(body),
        created_at: Set(now),
        updated_at: Set(now),
    }
    .insert(&state.db)
    .await?;
    Ok(())
}

/// The latest of `revisions` (oldest first) recorded at or before `op_seq`.
pub(super) fn revision_at(revisions: &[proposal_revision::Model], op_seq: i64) -> Option<i32> {
    revisions
        .iter()
        .rev()
        .find(|revision| revision.op_seq <= op_seq)
        .map(|revision| revision.version)
}

/// The reviews of `proposal`, oldest first, `with_commits` or without.
pub(super) async fn load_reviews(
    state: &AppState,
    proposal: &proposal::Model,
    revisions: &[proposal_revision::Model],
    only: Option<&[&str]>,
    with_commits: bool,
) -> ApiResult<Vec<ProposalReviewView>> {
    let found = proposal_review::Entity::find()
        .filter(proposal_review::Column::ProposalId.eq(proposal.id.clone()))
        .apply_if(only, |query, only| {
            query.filter(proposal_review::Column::Id.is_in(only.iter().copied()))
        })
        .order_by_asc(proposal_review::Column::CreatedAt)
        .order_by_asc(proposal_review::Column::Id)
        .all(&state.db)
        .await?;
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let mut commits: HashMap<ProposalReviewId, Vec<proposal_review_commit::Model>> = HashMap::new();
    if with_commits {
        for row in proposal_review_commit::Entity::find()
            .inner_join(proposal_review::Entity)
            .filter(proposal_review::Column::ProposalId.eq(proposal.id.clone()))
            .all(&state.db)
            .await?
        {
            commits.entry(row.review_id.clone()).or_default().push(row);
        }
    }
    let comments: HashMap<ProposalReviewId, i64> = proposal_diff_comment::Entity::find()
        .select_only()
        .column(proposal_diff_comment::Column::ReviewId)
        .column_as(
            Expr::col((
                proposal_diff_comment::Entity,
                proposal_diff_comment::Column::Id,
            ))
            .count(),
            "count",
        )
        .inner_join(proposal_review::Entity)
        .filter(proposal_review::Column::ProposalId.eq(proposal.id.clone()))
        .group_by(proposal_diff_comment::Column::ReviewId)
        .into_tuple()
        .all(&state.db)
        .await?
        .into_iter()
        .collect();
    let reviewers: HashSet<UserId> = found.iter().map(|review| review.user_id.clone()).collect();
    let project_id = work_item::Entity::find_by_id(proposal.work_item_id.clone())
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::internal(format!("proposal {} has no work item", proposal.id)))?
        .project_id;
    let counted = service::maintainers(
        state,
        &project_id,
        reviewers.iter().filter(|id| **id != proposal.author_id),
    )
    .await?;
    let names = service::usernames(state, reviewers).await?;
    Ok(found
        .into_iter()
        .map(|review| {
            let mut covered = commits.remove(&review.id).unwrap_or_default();
            covered.sort_by(|a, b| (&a.change_id, &a.commit_id).cmp(&(&b.change_id, &b.commit_id)));
            ProposalReviewView {
                id: review.id.to_string(),
                author: names.get(&review.user_id).cloned().unwrap_or_default(),
                counts: review.state == ProposalReviewState::Approved
                    && counted.contains(&review.user_id),
                state: review.state,
                body: review.content,
                op_seq: review.op_seq,
                revision: revision_at(revisions, review.op_seq).map(i64::from),
                group_id: review.target_group_id.map(|id| id.to_string()),
                commits: covered
                    .into_iter()
                    .map(|row| ReviewedCommit {
                        change_id: row.change_id,
                        commit_id: row.commit_id,
                    })
                    .collect(),
                comment_count: comments.get(&review.id).copied().unwrap_or(0),
                created_at: review.created_at,
            }
        })
        .collect())
}

fn stack_of(current: &Current) -> ApiResult<&Stack> {
    current
        .stack
        .as_ref()
        .ok_or_else(|| service::gate_error(GateError::StackUnavailable, &current.row))
}

/// Submits a review of proposal `#number` by `caller` (see the module documentation).
pub async fn submit(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    input: SubmitReview,
) -> ApiResult<ProposalReviewView> {
    // Held through the commit: no lifecycle change, merge pre-flight, or indexer run interleaves.
    let (target, _guard) = service::locked(state, path).await?;
    let current = service::current_in(state, caller, &target, number).await?;
    let row = &current.row;
    let verdict = input.state != ProposalReviewState::Commented;
    if verdict {
        service::ensure_mutable(row, true)?;
    }
    if row.proposal.author_id == caller.id && verdict {
        return Err(service::not_allowed(format!(
            "the author of proposal #{number} may only comment on it, not approve it or request \
             changes"
        )));
    }
    // What has merged or closed is only commented on, such as with comments held for a review.
    let stack = if row.is_active() && (verdict || current.stack.is_some()) {
        Some(stack_of(&current)?)
    } else {
        None
    };
    if verdict && input.head_commit_id.is_none() {
        return Err(ApiError::bad_request(
            "bad_commit_id",
            "a verdict needs the head_commit_id that it is about",
        ));
    }
    if let (Some(stack), Some(expected)) = (stack, &input.head_commit_id) {
        let head = stack.head().hex();
        if *expected != head {
            return Err(ApiError::conflict(
                "stale_state",
                format!("proposal #{number} is at {head} now, not {expected}: review the new head"),
            ));
        }
    }
    let (scope, group_id): (&[StackCommit], _) = match (&input.scope, stack) {
        (_, None) => (&[], None),
        (None, Some(stack)) => (stack.commits(), None),
        (Some(scope), Some(stack)) => {
            let partition = current
                .partition
                .as_ref()
                .ok_or_else(|| ApiError::internal("a readable stack has no partition"))?;
            let found = partition
                .groups
                .iter()
                .find_map(|group| {
                    let found = service::row_of(&current.groups, group)?;
                    (found.id.to_string() == scope.group_id)
                        .then(|| (stack.group_commits(group), Some(found.id.clone())))
                })
                .ok_or_else(|| {
                    ApiError::not_found(
                        "group_not_found",
                        format!(
                            "proposal #{number} has no unmerged group {}",
                            scope.group_id
                        ),
                    )
                })?;
            let ids = found.0.iter().map(|commit| commit.commit_id.hex());
            if !ids.eq(scope.commit_ids.iter().cloned()) {
                return Err(ApiError::conflict(
                    "stale_state",
                    "the group has other changes now: review it again",
                ));
            }
            found
        }
    };
    let body = input
        .body
        .filter(|body| !body.trim().is_empty())
        .map(|body| threads::comment_body(&body))
        .transpose()?;

    let threads: Vec<_> = proposal_diff_thread::Entity::find()
        .filter(proposal_diff_thread::Column::ProposalId.eq(row.proposal.id.clone()))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|thread| thread.id)
        .collect();
    let now = Utc::now();
    let id = ProposalReviewId::new();
    let txn = projects::write_txn(state).await?;
    check_limits(&txn, &row.proposal.id, caller).await?;
    let empty = input.state == ProposalReviewState::Commented && body.is_none();
    let op_seq = saturating_i64(current.snapshot.op_seq());
    proposal_review::ActiveModel {
        id: Set(id.clone()),
        proposal_id: Set(row.proposal.id.clone()),
        user_id: Set(caller.id.clone()),
        state: Set(input.state),
        content: Set(body.clone()),
        op_seq: Set(op_seq),
        target_group_id: Set(group_id.clone()),
        created_at: Set(now),
    }
    .insert(&txn)
    .await?;
    let attached = proposal_diff_comment::Entity::update_many()
        .col_expr(
            proposal_diff_comment::Column::ReviewId,
            Expr::value(Some(id.clone())),
        )
        .col_expr(proposal_diff_comment::Column::IsPending, Expr::value(false))
        .filter(proposal_diff_comment::Column::AuthorId.eq(caller.id.clone()))
        .filter(proposal_diff_comment::Column::IsPending.eq(true))
        .filter(proposal_diff_comment::Column::ThreadId.is_in(threads))
        .exec(&txn)
        .await?
        .rows_affected;
    check_text(&txn, &row.proposal.id, caller).await?;
    if empty && attached == 0 {
        // Dropping the transaction rolls the review back.
        return Err(ApiError::bad_request(
            "empty_review",
            "a comment review needs a body or pending diff comments",
        ));
    }
    // The held comments were not in anyone's way before.
    threads::check_room(&txn, &row.proposal.id, &caller.id).await?;
    let mut commits: Vec<ReviewedCommit> = scope
        .iter()
        .filter(|_| verdict)
        .map(|commit| ReviewedCommit {
            change_id: commit.change_id.reverse_hex(),
            commit_id: commit.commit_id.hex(),
        })
        .collect();
    if !commits.is_empty() {
        let rows = commits
            .iter()
            .map(|commit| proposal_review_commit::ActiveModel {
                review_id: Set(id.clone()),
                change_id: Set(commit.change_id.clone()),
                commit_id: Set(commit.commit_id.clone()),
            });
        proposal_review_commit::Entity::insert_many(rows)
            .exec(&txn)
            .await?;
        let approved = input.state == ProposalReviewState::Approved;
        record_verdict(&txn, &row.proposal.id, &caller.id, &commits, approved).await?;
    }
    rows::touch(&txn, &row.proposal.id, now).await?;
    txn.commit().await?;

    let counts = input.state == ProposalReviewState::Approved
        && can_maintain(&state.db, &target.row.id, caller).await?;
    let revisions = rows::revisions(&state.db, &row.proposal.id).await?;
    commits.sort_by(|a, b| (&a.change_id, &a.commit_id).cmp(&(&b.change_id, &b.commit_id)));
    Ok(ProposalReviewView {
        id: id.to_string(),
        author: caller.username.clone(),
        counts,
        state: input.state,
        body,
        op_seq,
        revision: revision_at(&revisions, op_seq).map(i64::from),
        group_id: group_id.map(|id| id.to_string()),
        commits,
        comment_count: saturating_i64(attached),
        created_at: now,
    })
}

/// Makes a verdict on `commits` the latest of `user` on their changes: `approved`, or not any more.
pub(crate) async fn record_verdict<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    user: &UserId,
    commits: &[ReviewedCommit],
    approved: bool,
) -> Result<(), DbErr> {
    let changes = commits.iter().map(|commit| commit.change_id.as_str());
    proposal_approval::Entity::delete_many()
        .filter(proposal_approval::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_approval::Column::ChangeId.is_in(changes))
        .filter(proposal_approval::Column::UserId.eq(user.clone()))
        .exec(db)
        .await?;
    if !approved || commits.is_empty() {
        return Ok(());
    }
    let rows = commits.iter().map(|commit| proposal_approval::ActiveModel {
        proposal_id: Set(proposal_id.clone()),
        change_id: Set(commit.change_id.clone()),
        commit_id: Set(commit.commit_id.clone()),
        user_id: Set(user.clone()),
    });
    proposal_approval::Entity::insert_many(rows)
        .exec(db)
        .await?;
    Ok(())
}

/// Fails if the reviews of the proposal, or those of `caller`, have more text than they may. Runs in
/// the transaction that added one, so dropping that undoes it.
async fn check_text<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    caller: &user::Model,
) -> ApiResult<()> {
    let length = "coalesce(sum(length(CAST(content AS BLOB))), 0)";
    let all = proposal_review::Entity::find()
        .select_only()
        .column_as(Expr::cust(length), "bytes")
        .filter(proposal_review::Column::ProposalId.eq(proposal_id.clone()));
    let own = all
        .clone()
        .filter(proposal_review::Column::UserId.eq(caller.id.clone()));
    for (bytes, max, whose) in [
        (own, MAX_USER_REVIEW_BYTES, "your reviews"),
        (all, MAX_REVIEW_BYTES, "the reviews"),
    ] {
        let bytes: Option<i64> = bytes.into_tuple().one(db).await?;
        if bytes.unwrap_or(0) > max {
            return Err(ApiError::conflict(
                "review_limit",
                format!(
                    "{whose} of a proposal have at most {max} bytes of text; add a comment instead"
                ),
            ));
        }
    }
    Ok(())
}

/// Fails if the proposal, or `caller` on it, has all the reviews it may have.
async fn check_limits<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    caller: &user::Model,
) -> ApiResult<()> {
    let all = proposal_review::Entity::find()
        .filter(proposal_review::Column::ProposalId.eq(proposal_id.clone()));
    let own = all
        .clone()
        .filter(proposal_review::Column::UserId.eq(caller.id.clone()));
    for (reviews, max, who) in [
        (own, MAX_USER_REVIEWS, "you have"),
        (all, MAX_REVIEWS, "the proposal has"),
    ] {
        if reviews.count(db).await? >= max {
            return Err(ApiError::conflict(
                "review_limit",
                format!("{who} {max} reviews already, which is the limit; add a comment instead"),
            ));
        }
    }
    Ok(())
}

/// The reviews of proposal `#number`, oldest first.
pub async fn list(
    state: &AppState,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<Vec<ProposalReviewView>> {
    let row = service::find_row(state, path, number).await?;
    let revisions = rows::revisions(&state.db, &row.proposal.id).await?;
    load_reviews(state, &row.proposal, &revisions, None, true).await
}

/// The content fingerprint of a side of a path: its tree values, conflict terms included.
fn side_key(value: &MergedTreeValue, key: &mut String) {
    for (index, term) in value.iter().enumerate() {
        if index > 0 {
            key.push(',');
        }
        match term {
            None => key.push('-'),
            Some(TreeValue::File { id, executable, .. }) => {
                key.push_str(if *executable { "x" } else { "f" });
                key.push_str(&id.hex());
            }
            Some(TreeValue::Symlink(id)) => {
                key.push('l');
                key.push_str(&id.hex());
            }
            Some(TreeValue::Tree(id)) => {
                key.push('t');
                key.push_str(&id.hex());
            }
            Some(TreeValue::GitSubmodule(id)) => {
                key.push('g');
                key.push_str(&id.hex());
            }
        }
    }
}

/// The paths of the stack's combined diff with the content fingerprint of each (see the module
/// documentation).
async fn combined_files(snapshot: &Snapshot, stack: &Stack) -> ApiResult<BTreeMap<String, String>> {
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let (base, head) = (stack.start().clone(), stack.head().clone());
    let timeout = project.limits().revset_timeout;
    job::run(&project.clone(), Some(timeout), move || {
        futures::executor::block_on(async {
            let head_commit = repo.store().get_commit_async(&head).await;
            let head_tree = head_commit.map_err(backend_err)?.tree();
            let (_, base_tree) = combined_base_tree(&repo, &[(base, head)]).await?;
            job::count_reads(job::Reads::Diff);
            for tree in [&base_tree, &head_tree] {
                merges::check_width(tree).await.map_err(backend_err)?;
            }
            let mut stream = base_tree.diff_stream(&head_tree, &EverythingMatcher);
            let mut files = BTreeMap::new();
            while let Some(entry) = stream.next().await {
                job::check()?;
                let values = entry.values.map_err(backend_err)?;
                let mut key = String::new();
                side_key(&values.before, &mut key);
                key.push_str("..");
                side_key(&values.after, &mut key);
                files.insert(
                    entry.path.as_internal_file_string().to_owned(),
                    blake3::hash(key.as_bytes()).to_hex().to_string(),
                );
            }
            Ok(files)
        })
    })
    .await
}

/// The caller's progress on the current stack.
async fn progress_of(
    state: &AppState,
    caller: Option<&user::Model>,
    current: &Current,
) -> ApiResult<ProposalReviewProgress> {
    let proposal_id = &current.row.proposal.id;
    let Some(stack) = &current.stack else {
        return Ok(ProposalReviewProgress::default());
    };
    let files = match combined_files(&current.snapshot, stack).await {
        // The Files tab says so, and has no files to mark.
        Err(err) if merges::is_too_complex(&err) => None,
        files => Some(files?),
    };
    let file_count = files.as_ref().map(|files| saturating_i64(files.len()));
    let files = files.unwrap_or_default();
    let mut changes: Vec<_> = stack.commits().iter().map(|c| &c.change_id).collect();
    changes.sort();
    changes.dedup();
    let totals = ProposalReviewProgress {
        file_count,
        change_count: saturating_i64(changes.len()),
        ..ProposalReviewProgress::default()
    };
    // A visitor marks nothing.
    let Some(caller) = caller else {
        return Ok(totals);
    };
    let viewed_files: Vec<String> = proposal_file_view::Entity::find()
        .filter(proposal_file_view::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_file_view::Column::UserId.eq(caller.id.clone()))
        .order_by_asc(proposal_file_view::Column::FilePath)
        .all(&state.db)
        .await?
        .into_iter()
        .filter(|view| files.get(&view.file_path) == Some(&view.commit_id))
        .map(|view| view.file_path)
        .collect();
    let marks: HashMap<String, String> = proposal_change_review::Entity::find()
        .filter(proposal_change_review::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_change_review::Column::UserId.eq(caller.id.clone()))
        .all(&state.db)
        .await?
        .into_iter()
        .map(|mark| (mark.change_id, mark.commit_id))
        .collect();
    let mut reviewed_changes = Vec::new();
    for commit in stack.commits() {
        let change = commit.change_id.reverse_hex();
        if marks.get(&change) == Some(&commit.commit_id.hex())
            && !reviewed_changes.contains(&change)
        {
            reviewed_changes.push(change);
        }
    }
    Ok(ProposalReviewProgress {
        files_viewed: saturating_i64(viewed_files.len()),
        viewed_files,
        changes_reviewed: saturating_i64(reviewed_changes.len()),
        reviewed_changes,
        ..totals
    })
}

/// The caller's `Viewed` and reviewed-change progress on proposal `#number`.
pub async fn progress<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalReviewProgress> {
    let caller = caller.into();
    let current = service::current(state, caller, path, number).await?;
    progress_of(state, caller, &current).await
}

/// Marks the file `file_path` of proposal `#number` viewed by `caller` at its current content,
/// or clears the mark.
pub async fn set_file_viewed(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    file_path: &str,
    viewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let current = service::current(state, caller, path, number).await?;
    service::ensure_mutable(&current.row, true)?;
    let proposal_id = &current.row.proposal.id;
    // The combined diff is jj work: it runs before the transaction, which stays short.
    let fingerprint = if viewed {
        let files = combined_files(&current.snapshot, stack_of(&current)?).await?;
        Some(files.get(file_path).cloned().ok_or_else(|| {
            ApiError::not_found(
                "file_not_changed",
                format!("proposal #{number} does not change {file_path}"),
            )
        })?)
    } else {
        None
    };
    let txn = projects::write_txn(state).await?;
    proposal_file_view::Entity::delete_many()
        .filter(proposal_file_view::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_file_view::Column::UserId.eq(caller.id.clone()))
        .filter(proposal_file_view::Column::FilePath.eq(file_path))
        .exec(&txn)
        .await?;
    if let Some(fingerprint) = fingerprint {
        proposal_file_view::ActiveModel {
            proposal_id: Set(proposal_id.clone()),
            user_id: Set(caller.id.clone()),
            file_path: Set(file_path.to_owned()),
            commit_id: Set(fingerprint),
            viewed_at: Set(Utc::now()),
        }
        .insert(&txn)
        .await?;
    }
    txn.commit().await?;
    progress_of(state, Some(caller), &current).await
}

/// Marks the change `change_id` of proposal `#number` reviewed by `caller` at its current
/// commit, or clears the mark.
pub async fn set_change_reviewed(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    change_id: &str,
    reviewed: bool,
) -> ApiResult<ProposalReviewProgress> {
    let current = service::current(state, caller, path, number).await?;
    service::ensure_mutable(&current.row, true)?;
    let proposal_id = &current.row.proposal.id;
    let txn = projects::write_txn(state).await?;
    proposal_change_review::Entity::delete_many()
        .filter(proposal_change_review::Column::ProposalId.eq(proposal_id.clone()))
        .filter(proposal_change_review::Column::UserId.eq(caller.id.clone()))
        .filter(proposal_change_review::Column::ChangeId.eq(change_id))
        .exec(&txn)
        .await?;
    if reviewed {
        let stack = stack_of(&current)?;
        let commit: &CommitId = rows::change_id(change_id)
            .and_then(|change| stack.commit_of(&change))
            .ok_or_else(|| {
                ApiError::not_found(
                    "change_not_found",
                    format!("change {change_id} is not in proposal #{number}"),
                )
            })?;
        proposal_change_review::ActiveModel {
            proposal_id: Set(proposal_id.clone()),
            user_id: Set(caller.id.clone()),
            change_id: Set(change_id.to_owned()),
            commit_id: Set(commit.hex()),
            reviewed_at: Set(Utc::now()),
        }
        .insert(&txn)
        .await?;
    }
    txn.commit().await?;
    progress_of(state, Some(caller), &current).await
}

/// Where an entry of the timeline is: they are sorted by time, then by the order that the kinds happen
/// in at one instant, then by ID.
#[derive(FromQueryResult)]
struct EntryKey {
    created_at: DateTime<Utc>,
    kind: i64,
    id: String,
}

/// The tables of the timeline in the order of [`EntryKey::kind`], each with its column of the
/// proposal, or of its work item.
const ENTRY_TABLES: [(&str, &str); 4] = [
    ("proposal_revisions", "proposal_id = ?1"),
    ("proposal_events", "proposal_id = ?1"),
    ("proposal_reviews", "proposal_id = ?1"),
    ("thread_comments", "work_item_id = ?2"),
];

/// The last entries of the timeline of `proposal`, up to the one with the ID `until`, newest first:
/// one more than a page may have.
async fn entry_keys(
    db: &DatabaseConnection,
    proposal: &proposal::Model,
    until: Option<&str>,
) -> Result<Vec<EntryKey>, DbErr> {
    let tables = || ENTRY_TABLES.iter().enumerate();
    let of = [
        proposal.id.as_str().into(),
        proposal.work_item_id.as_str().into(),
    ];
    let last = match until {
        None => None,
        Some(until) => {
            let found: Vec<_> = tables()
                .map(|(kind, (table, of))| {
                    format!(
                        "SELECT {kind} AS kind, id, created_at FROM {table} WHERE {of} AND id = ?3"
                    )
                })
                .collect();
            let values = of.iter().cloned().chain([until.into()]);
            let found = EntryKey::find_by_statement(statement(found.join(" UNION ALL "), values));
            let Some(last) = found.one(db).await? else {
                return Ok(Vec::new());
            };
            Some(last)
        }
    };
    let up_to = |kind| match last {
        Some(_) => format!("AND (created_at, {kind}, id) <= (?4, ?5, ?6)"),
        None => String::new(),
    };
    let entries: Vec<_> = tables()
        .map(|(kind, (table, of))| {
            format!(
                "SELECT * FROM (SELECT {kind} AS kind, id, created_at FROM {table}
                 WHERE {of} {} ORDER BY created_at DESC, id DESC LIMIT ?3)",
                up_to(kind)
            )
        })
        .collect();
    let sql = format!(
        "{} ORDER BY created_at DESC, kind DESC, id DESC LIMIT ?3",
        entries.join(" UNION ALL ")
    );
    let mut values = of.to_vec();
    values.push((PAGE_SIZE + 1).into());
    if let Some(last) = last {
        values.extend([last.created_at.into(), last.kind.into(), last.id.into()]);
    }
    EntryKey::find_by_statement(statement(sql, values))
        .all(db)
        .await
}

/// The latest review of each reviewer on each group, in the order of their first one.
async fn reviewers(state: &AppState, proposal_id: &ProposalId) -> ApiResult<Vec<ProposalReviewer>> {
    type Review = (UserId, ProposalReviewState, Option<ProposalMergeGroupId>);
    let reviews: Vec<Review> = proposal_review::Entity::find()
        .select_only()
        .column(proposal_review::Column::UserId)
        .column(proposal_review::Column::State)
        .column(proposal_review::Column::TargetGroupId)
        .filter(proposal_review::Column::ProposalId.eq(proposal_id.clone()))
        .order_by_asc(proposal_review::Column::CreatedAt)
        .order_by_asc(proposal_review::Column::Id)
        .into_tuple()
        .all(&state.db)
        .await?;
    let mut at = HashMap::new();
    let mut latest: Vec<Review> = Vec::new();
    for review in reviews {
        let index = *at
            .entry((review.0.clone(), review.2.clone()))
            .or_insert(latest.len());
        match latest.get_mut(index) {
            Some(earlier) => *earlier = review,
            None => latest.push(review),
        }
    }
    let names = service::usernames(state, latest.iter().map(|review| review.0.clone())).await?;
    Ok(latest
        .into_iter()
        .filter_map(|(user, state, group)| {
            Some(ProposalReviewer {
                username: names.get(&user)?.clone(),
                state,
                group_id: group.map(|id| id.to_string()),
            })
        })
        .collect())
}

/// The last page of the activity timeline of proposal `#number`, or the one that ends with the entry
/// `until`, if that isn't one of the last.
pub async fn timeline<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
    until: Option<&str>,
) -> ApiResult<ProposalTimeline> {
    let caller = caller.into();
    let row = service::find_row(state, path, number).await?;
    let proposal = &row.proposal;
    let reviewers = reviewers(state, &proposal.id).await?;
    let keys = entry_keys(&state.db, proposal, None).await?;
    let page = timeline_page(state, caller, proposal, &keys).await?;
    if let Some(until) = until
        && page.1.is_some()
        && !keys[..page.0.len()].iter().any(|key| key.id == until)
    {
        let keys = entry_keys(&state.db, proposal, Some(until)).await?;
        if !keys.is_empty() {
            let (items, earlier) = timeline_page(state, caller, proposal, &keys).await?;
            return Ok(ProposalTimeline {
                items,
                earlier,
                later: true,
                reviewers,
            });
        }
    }
    let (items, earlier) = page;
    Ok(ProposalTimeline {
        items,
        earlier,
        later: false,
        reviewers,
    })
}

/// The entries of `keys` (newest first) that fit on a page, oldest first, and the ID of the one before
/// them.
async fn timeline_page(
    state: &AppState,
    caller: Option<&user::Model>,
    proposal: &proposal::Model,
    keys: &[EntryKey],
) -> ApiResult<(Vec<ProposalTimelineItem>, Option<String>)> {
    let ids = |kind| -> Vec<&str> {
        (keys.iter().filter(|key| key.kind == kind))
            .map(|key| key.id.as_str())
            .collect()
    };
    let revisions = rows::revisions(&state.db, &proposal.id).await?;
    let events = proposal_event::Entity::find()
        .filter(proposal_event::Column::Id.is_in(ids(1)))
        .all(&state.db)
        .await?;
    let reviews = load_reviews(state, proposal, &revisions, Some(&ids(2)), false).await?;
    let comments = thread_comment::Entity::find()
        .filter(thread_comment::Column::Id.is_in(ids(3)))
        .all(&state.db)
        .await?;
    let names = service::usernames(
        state,
        comments
            .iter()
            .map(|comment| comment.author_id.clone())
            .chain(events.iter().filter_map(|event| event.actor_id.clone()))
            .chain(
                revisions
                    .iter()
                    .filter_map(|revision| revision.actor_id.clone()),
            ),
    )
    .await?;
    // The payload of a link names the other proposal, whose project `caller` may not read. One
    // that moved since is left out too, as its old path tells nothing about who may read it.
    let linked = |event: &proposal_event::Model| {
        matches!(
            event.kind,
            ProposalEventKind::LinkAdded | ProposalEventKind::LinkRemoved
        )
    };
    let paths = (events.iter().filter(|event| linked(event)))
        .filter_map(|event| event.payload.as_ref()?["path"].as_str())
        .collect();
    let readable =
        access::readable_paths(&state.db, caller.map(|caller| &caller.id), paths).await?;
    let payload = |event: &proposal_event::Model| {
        let payload = event.payload.as_ref()?;
        if linked(event)
            && !payload["path"]
                .as_str()
                .is_some_and(|path| readable.contains(path))
        {
            return Some(json!({ "kind": payload["kind"] }).to_string());
        }
        Some(payload.to_string())
    };
    let name = |id: Option<&UserId>| id.and_then(|id| names.get(id).cloned());
    let item = |kind, created_at, actor| ProposalTimelineItem {
        kind,
        created_at,
        actor,
        comment: None,
        review: None,
        event: None,
        revision: None,
    };
    let mut entries: HashMap<String, ProposalTimelineItem> = HashMap::new();
    for revision in &revisions {
        let mut entry = item(
            TimelineKind::Revision,
            revision.created_at,
            name(revision.actor_id.as_ref()),
        );
        entry.revision = Some(ProposalRevisionView::of(revision, &names));
        entries.insert(revision.id.to_string(), entry);
    }
    for event in events {
        let mut entry = item(
            TimelineKind::Event,
            event.created_at,
            name(event.actor_id.as_ref()),
        );
        entry.event = Some(TimelineEvent {
            id: event.id.to_string(),
            kind: event.kind,
            payload: payload(&event),
        });
        entries.insert(event.id.to_string(), entry);
    }
    for review in reviews {
        let mut entry = item(
            TimelineKind::Review,
            review.created_at,
            Some(review.author.clone()),
        );
        let id = review.id.clone();
        entry.review = Some(review);
        entries.insert(id, entry);
    }
    for comment in comments {
        let mut entry = item(
            TimelineKind::Comment,
            comment.created_at,
            name(Some(&comment.author_id)),
        );
        let id = comment.id.to_string();
        entry.comment = Some(TimelineComment {
            id: id.clone(),
            body: comment.content,
            updated_at: comment.updated_at,
        });
        entries.insert(id, entry);
    }
    // A row that was deleted since has no entry.
    let mut items: Vec<_> = (keys.iter())
        .filter_map(|key| Some((&key.id, entries.remove(&key.id)?)))
        .collect();
    let length = issues::page_length(items.iter().map(|(_, item)| {
        let review = item.review.as_ref().and_then(|review| review.body.as_ref());
        let comment = item.comment.as_ref().map(|comment| &comment.body);
        review.or(comment).map_or(0, String::len)
    }));
    let earlier = items.get(length).map(|(id, _)| (*id).clone());
    items.truncate(length);
    let items = items.into_iter().rev().map(|(_, item)| item).collect();
    Ok((items, earlier))
}
