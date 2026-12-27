//! Inline diff comment threads of proposals: a thread sits on a line of one
//! side of a commit's diff in some revision's stack, is anchored to the change that last touched
//! that line, and is positioned at any revision by following that change.
//!
//! - **Anchor.** A thread on the `new` side of commit `C` (revision `R`, stack `base..head`)
//!   blames the line within `base..C` ([`Snapshot::line_origin`]): it is anchored to the change
//!   of the commit `X` that last changed it, at the line's number in `X`. A line no commit of the
//!   stack touched, also when one that landed before did, anchors to `C`'s change, as does a line on the `old` side (the merge of `C`'s
//!   parents), a line of a file one of whose versions blame would read is too large, at the
//!   line as given. The row keeps the change, `X` (`original_commit_id`), `R`
//!   (`original_revision_version`), and the line.
//! - **Position at revision `V`** (`V ≥ R`; threads younger than `V` are left out): the
//!   anchor's commit in `V`'s stack (or, once its group landed, in the merged group's range; a
//!   group squashed into one commit holds all its changes, so that commit stands for each);
//!   the line maps from `X`'s text of the file on the thread's side to that commit's
//!   ([`Snapshot::map_lines`], in a job). A line that was changed or removed makes the thread
//!   outdated (`rewritten`), as does a change that left the stack (`anchor_lost`: abandoned, or
//!   squashed into another change by a push, or a stack that cannot be read any more) and a side
//!   too large to read (`too_large`). An outdated thread names the first revision after `R`
//!   where it was no longer current (`addressed_in`, Evolution's `Addressed in rev N`); it is
//!   left out when the request's budget ran out before it was found. Rebases that leave the line
//!   alone keep it current.
//! - **Comments.** The first comment opens the thread. Anyone who can read the proposal may
//!   comment; a comment is edited by its author only, and deleted by its author or a maintainer.
//!   Deleting the last one deletes the thread. Replies and deletions of one thread are serialized (each locks the
//!   thread's row first), and whether the thread is empty is decided after the deletion, so a
//!   reply is never lost to a concurrent deletion. A pending comment (`is_pending`, no review)
//!   is part of its author's review in progress, so a merged or closed proposal takes no new ones: only its author sees it (other users' pending
//!   comments are never loaded), and a thread none of whose comments the caller sees does not
//!   exist for them. Submitting a review ([`super::reviews::submit`]) attaches the pending
//!   comments.
//! - **Resolve.** The proposal's author, the thread's starter (author of its first comment), or
//!   a maintainer ([`can_maintain`](crate::server::projects::can_maintain)) resolves and
//!   unresolves a thread.
//! - **Bounds.** A proposal has at most [`MAX_THREADS`] threads, and its diff comments' bodies
//!   total at most [`MAX_COMMENT_BYTES`] (`409 thread_limit` / `comment_limit`), without what other
//!   users hold for a review, which is at most [`MAX_PENDING`] comments and [`MAX_PENDING_BYTES`]
//!   each. A request's jj
//!   work shares one deadline ([`Budget`]: [`REQUEST_TIMEOUTS`] times
//!   [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout)), loads at most
//!   [`MAX_REQUEST_STACKS`] revision stacks beside the positioned revision's and the landed
//!   groups', and maps at most [`MAX_LINE_MAPS`] lines; a line-map job keeps at most
//!   [`TEXT_CACHE_BYTES`] of texts. Opening a thread looks for its commit in the newest
//!   [`MAX_REQUEST_STACKS`] revisions.
//!
//! Errors: `proposal_not_found`, `thread_not_found`, `comment_not_found`, `revision_not_found`
//! (404); `bad_line` (past the end, below 1, or a binary file), `bad_body`, `bad_commit_id`,
//! `bad_change_id` (not the commit's change), `bad_path`, `unknown_commit` (in no searched
//! revision's stack) (400); `not_allowed` (403); `thread_limit`, `comment_limit` (409);
//! `file_too_large` (422, a side over
//! [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes));
//! `timeout` (503, the request's deadline passed).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait, DbErr,
    EntityTrait, FromQueryResult, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
};
use serde::Deserialize;
use treat::axum::http::StatusCode;

use super::ranges;
use super::rows;
use super::rows::Row;
use super::service;
use super::service::Target;
use super::service::not_allowed;
use super::stack;
use super::stack::Stack;
use crate::AppState;
use crate::server::entities::{
    proposal_diff_comment, proposal_diff_thread, proposal_merge_group, proposal_revision, user,
};
use crate::server::enums::{DiffSide, ProposalGroupState, ProposalMergeStrategy};
use crate::server::error::{ApiError, ApiResult};
use crate::server::num::saturating_i64;
use crate::server::projects;
use crate::server::query::statement;
use crate::server::repo::annotate::{FileText, LineQuery, Mapped, TextRead, line_count};
use crate::server::repo::diffs::CommitRange;
use crate::server::repo::job::{JobError, MERGES_BUSY};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{
    ProjectId, ProposalDiffCommentId, ProposalDiffThreadId, ProposalId, UserId,
};

/// Largest comment body, in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Most threads of one proposal.
pub const MAX_THREADS: i64 = 1_000;
/// Most bytes of the bodies of one proposal's diff comments together (as the database counts
/// text length: characters).
pub const MAX_COMMENT_BYTES: i64 = 16 << 20;
/// Most comments of one proposal that a user holds for a review.
pub const MAX_PENDING: i64 = 200;
/// Most bytes of the bodies of those.
pub const MAX_PENDING_BYTES: i64 = 2 << 20;
/// How long one request for review data (threads, the Evolution matrix, an interdiff) may run
/// its jj jobs together, in multiples of
/// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
pub const REQUEST_TIMEOUTS: u32 = 2;
/// Most revision stacks one request loads, beside those it cannot do without (the revisions it
/// positions at or compares, and landed groups).
pub const MAX_REQUEST_STACKS: usize = 64;
/// Most line maps one request computes.
pub const MAX_LINE_MAPS: usize = 4_096;
/// Most bytes of texts a line-map job keeps between its line maps.
pub const TEXT_CACHE_BYTES: u64 = 32 << 20;

/// The jj work one request for review data may do (see the module documentation): one deadline
/// for all its jobs and a number of revision stacks to load.
pub(super) struct Budget {
    deadline: tokio::time::Instant,
    stacks: usize,
}

impl Budget {
    pub(super) fn new(snapshot: &Snapshot) -> Self {
        Self {
            deadline: tokio::time::Instant::now()
                + snapshot.project().limits().revset_timeout * REQUEST_TIMEOUTS,
            stacks: MAX_REQUEST_STACKS,
        }
    }

    /// Runs `work` until the deadline; past it, the work is cancelled and fails with `timeout`.
    pub(super) async fn run<T>(&self, work: impl Future<Output = ApiResult<T>>) -> ApiResult<T> {
        tokio::time::timeout_at(self.deadline, work)
            .await
            .unwrap_or_else(|_| Err(JobError::TimedOut.into()))
    }

    /// Takes one of the stacks to load; `false` when none are left.
    pub(super) fn take_stack(&mut self) -> bool {
        let left = self.stacks > 0;
        self.stacks = self.stacks.saturating_sub(1);
        left
    }

    /// The stack `base..head` ([`stack::load`]) before the deadline; `None` when it cannot be
    /// read (pruned, or too large).
    pub(super) async fn stack(
        &self,
        snapshot: &Snapshot,
        base: &CommitId,
        head: &CommitId,
    ) -> ApiResult<Option<Stack>> {
        match self.run(stack::load(snapshot, base, head)).await {
            Ok(stack) => Ok(Some(stack)),
            Err(err) if stack::unreadable(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Whether `err` is a deadline that passed.
pub(super) fn timed_out(err: &ApiError) -> bool {
    ["timeout", MERGES_BUSY].contains(&err.code)
}

/// One comment of a thread.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffComment {
    pub id: String,
    pub thread_id: String,
    /// The author's username.
    pub author: String,
    pub body: String,
    /// Part of the author's review in progress; only the author sees it.
    pub pending: bool,
    /// The review that submitted it.
    pub review_id: Option<String>,
    /// The caller may delete it: they wrote it or maintain the project.
    pub can_delete: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Why a thread has no line at a revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutdatedReason {
    /// The commented line was changed or removed.
    Rewritten,
    /// The anchor change left the stack (abandoned or squashed), or the stack cannot be read.
    AnchorLost,
    /// A side of the file is too large to map the line.
    TooLarge,
}

/// Where a thread's line is at a revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadPosition {
    /// The anchor change's commit at the revision.
    pub commit_id: String,
    /// 1-based line on the thread's side of that commit's diff.
    pub line: i64,
}

/// A thread positioned at a revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffThread {
    pub id: String,
    /// The change that last touched the line (reverse hex).
    pub change_id: String,
    pub file_path: String,
    pub side: DiffSide,
    /// 1-based line in `original_commit_id`.
    pub line: i64,
    /// The anchor change's commit when the thread was opened.
    pub original_commit_id: String,
    /// The revision the thread was opened on.
    pub original_revision: i64,
    /// The revision the thread is positioned at.
    pub revision: i64,
    /// The line at `revision`; `None` when outdated.
    pub position: Option<ThreadPosition>,
    pub outdated: Option<OutdatedReason>,
    /// The first revision after `original_revision` where the thread was outdated, when it is
    /// outdated at `revision` and the request's budget sufficed to find it.
    pub addressed_in: Option<i64>,
    /// The username of the author of the first comment.
    pub starter: String,
    pub resolved: bool,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    /// The comments the caller sees, oldest first.
    pub comments: Vec<DiffComment>,
}

/// The threads of one file at a revision, for the Files tab.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileThreads {
    pub file_path: String,
    pub threads: i64,
    pub unresolved: i64,
}

/// The threads of a proposal at a revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffThreads {
    /// The revision; `None` before the proposal's first revision was recorded.
    pub revision: Option<i64>,
    /// Oldest first.
    pub threads: Vec<DiffThread>,
    /// Per file path, in path order.
    pub files: Vec<FileThreads>,
}

/// The line of a positioned thread in a tree-to-tree diff, in that side's coordinates.
#[treat::schema(rename_all = "snake_case")]
pub struct RangeThreadLine {
    pub thread_id: String,
    pub line: i64,
}

#[treat::schema(rename_all = "snake_case")]
pub struct RangeThreads {
    pub data: DiffThreads,
    pub lines: Vec<RangeThreadLine>,
}

/// The result of deleting a comment.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeletedComment {
    /// It was the thread's last comment, so the thread is gone too.
    pub thread_deleted: bool,
}

/// The body of `POST …/proposals/{n}/threads`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewThread {
    /// The change of `commit_id` (reverse hex).
    pub change_id: String,
    /// The commit whose diff is commented, in some revision's stack.
    pub commit_id: String,
    pub file_path: String,
    pub side: DiffSide,
    /// 1-based line on `side`.
    pub line: i64,
    pub body: String,
    #[serde(default)]
    pub pending: bool,
}

/// A thread the web opens: its line, as in [`NewThread`], and its first comment.
#[treat::schema(rename_all = "snake_case")]
pub struct ThreadDraft {
    pub change_id: String,
    pub commit_id: String,
    pub file_path: String,
    pub side: DiffSide,
    pub line: i64,
    pub body: String,
    pub pending: bool,
}

impl From<ThreadDraft> for NewThread {
    fn from(draft: ThreadDraft) -> Self {
        Self {
            change_id: draft.change_id,
            commit_id: draft.commit_id,
            file_path: draft.file_path,
            side: draft.side,
            line: draft.line,
            body: draft.body,
            pending: draft.pending,
        }
    }
}

/// The body of `POST …/threads/{thread_id}/comments`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewComment {
    pub body: String,
    #[serde(default)]
    pub pending: bool,
}

/// The body of `PATCH …/threads/{thread_id}/comments/{comment_id}`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommentEdit {
    pub body: String,
}

/// The project, its current snapshot, and the proposal.
struct Context {
    target: Target,
    snapshot: Snapshot,
    row: Row,
}

async fn context(state: &AppState, path: &ProjectPath, number: i32) -> ApiResult<Context> {
    let target = service::target(state, path).await?;
    let snapshot = state.registry.snapshot(path).await?;
    let row = service::find(state, &target, number).await?;
    Ok(Context {
        target,
        snapshot,
        row,
    })
}

fn thread_not_found(id: &str) -> ApiError {
    ApiError::not_found("thread_not_found", format!("no thread {id}"))
}

fn comment_not_found(id: &str) -> ApiError {
    ApiError::not_found("comment_not_found", format!("no comment {id}"))
}

fn bad_line(message: impl Into<String>) -> ApiError {
    ApiError::bad_request("bad_line", message)
}

/// A comment body, trimmed: not blank and at most [`MAX_BODY_BYTES`].
pub(super) fn comment_body(text: &str) -> ApiResult<String> {
    let text = text.trim();
    if text.is_empty() {
        return Err(ApiError::bad_request("bad_body", "a comment needs a body"));
    }
    if text.len() > MAX_BODY_BYTES {
        return Err(ApiError::bad_request(
            "bad_body",
            format!("a comment has at most {MAX_BODY_BYTES} bytes"),
        ));
    }
    Ok(text.to_owned())
}

/// Fails once the threads or the diff comment bytes of `proposal_id` that `caller` sees are over
/// their bounds ([`MAX_THREADS`], [`MAX_COMMENT_BYTES`]), or those that they hold for a review
/// ([`MAX_PENDING`], [`MAX_PENDING_BYTES`]). What others hold is not in the way, as nobody else could
/// tell or do anything about it. Runs in the transaction that added to them, after the addition, so
/// dropping the transaction undoes it.
pub(super) async fn check_room<C: ConnectionTrait>(
    db: &C,
    proposal_id: &ProposalId,
    caller: &UserId,
) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Used {
        threads: i64,
        bytes: i64,
        pending: i64,
        pending_bytes: i64,
    }
    let used = Used::find_by_statement(statement(
        "SELECT count(DISTINCT c.thread_id) AS threads, coalesce(sum(length(c.body)), 0) AS bytes,
             coalesce(sum(c.is_pending), 0) AS pending,
             coalesce(sum(CASE WHEN c.is_pending THEN length(c.body) END), 0) AS pending_bytes
         FROM proposal_diff_threads t JOIN proposal_diff_comments c ON c.thread_id = t.id
         WHERE t.proposal_id = ?1 AND (NOT c.is_pending OR c.author_id = ?2)",
        [proposal_id.as_str().into(), caller.as_str().into()],
    ))
    .one(db)
    .await?
    .ok_or_else(|| ApiError::internal("a count gave nothing"))?;
    if used.pending > MAX_PENDING || used.pending_bytes > MAX_PENDING_BYTES {
        return Err(ApiError::conflict(
            "comment_limit",
            format!(
                "you can hold at most {MAX_PENDING} comments and {MAX_PENDING_BYTES} bytes for a \
                 review; submit it first"
            ),
        ));
    }
    if used.threads > MAX_THREADS {
        return Err(ApiError::conflict(
            "thread_limit",
            format!("a proposal has at most {MAX_THREADS} diff threads"),
        ));
    }
    if used.bytes > MAX_COMMENT_BYTES {
        return Err(ApiError::conflict(
            "comment_limit",
            format!("the diff comments of a proposal total at most {MAX_COMMENT_BYTES} bytes"),
        ));
    }
    Ok(())
}

/// Locks the row of thread `id` in the transaction `db`, so replies and deletions of the thread
/// run one at a time; `false` when the thread is gone.
async fn lock_thread<C: ConnectionTrait>(db: &C, id: &ProposalDiffThreadId) -> ApiResult<bool> {
    let locked = proposal_diff_thread::Entity::update_many()
        .col_expr(
            proposal_diff_thread::Column::ResolvedAt,
            Expr::col(proposal_diff_thread::Column::ResolvedAt).into(),
        )
        .filter(proposal_diff_thread::Column::Id.eq(id.clone()))
        .exec(db)
        .await?
        .rows_affected;
    Ok(locked > 0)
}

/// A thread with the comments a caller sees, oldest first.
struct Loaded {
    thread: proposal_diff_thread::Model,
    /// The author of the first comment, whether or not the caller sees it.
    starter: Option<UserId>,
    comments: Vec<proposal_diff_comment::Model>,
}

/// The threads of a proposal (only `only`, when given) that `caller` sees, with the comments
/// they see (everything but other users' pending comments, filtered by the database), oldest
/// first.
async fn load(
    state: &AppState,
    row: &Row,
    only: Option<&ProposalDiffThreadId>,
    caller: Option<&user::Model>,
) -> ApiResult<Vec<Loaded>> {
    let mut query = proposal_diff_thread::Entity::find()
        .filter(proposal_diff_thread::Column::ProposalId.eq(row.proposal.id.clone()));
    if let Some(id) = only {
        query = query.filter(proposal_diff_thread::Column::Id.eq(id.clone()));
    }
    let threads = query
        .order_by_asc(proposal_diff_thread::Column::CreatedAt)
        .order_by_asc(proposal_diff_thread::Column::Id)
        .all(&state.db)
        .await?;
    if threads.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<ProposalDiffThreadId> = threads.iter().map(|thread| thread.id.clone()).collect();
    let mut starters: HashMap<ProposalDiffThreadId, UserId> = HashMap::new();
    let authors: Vec<(ProposalDiffThreadId, UserId)> = proposal_diff_comment::Entity::find()
        .select_only()
        .column(proposal_diff_comment::Column::ThreadId)
        .column(proposal_diff_comment::Column::AuthorId)
        .filter(proposal_diff_comment::Column::ThreadId.is_in(ids.clone()))
        .order_by_asc(proposal_diff_comment::Column::CreatedAt)
        .order_by_asc(proposal_diff_comment::Column::Id)
        .into_tuple()
        .all(&state.db)
        .await?;
    for (thread, author) in authors {
        starters.entry(thread).or_insert(author);
    }
    let mut comments: HashMap<ProposalDiffThreadId, Vec<proposal_diff_comment::Model>> =
        HashMap::new();
    for comment in
        proposal_diff_comment::Entity::find()
            .filter(proposal_diff_comment::Column::ThreadId.is_in(ids))
            .filter(
                Condition::any()
                    .add(proposal_diff_comment::Column::IsPending.eq(false))
                    .add_option(caller.map(|caller| {
                        proposal_diff_comment::Column::AuthorId.eq(caller.id.clone())
                    })),
            )
            .order_by_asc(proposal_diff_comment::Column::CreatedAt)
            .order_by_asc(proposal_diff_comment::Column::Id)
            .all(&state.db)
            .await?
    {
        comments
            .entry(comment.thread_id.clone())
            .or_default()
            .push(comment);
    }
    Ok(threads
        .into_iter()
        .filter_map(|thread| {
            let comments = comments.remove(&thread.id)?;
            Some(Loaded {
                starter: starters.remove(&thread.id),
                comments,
                thread,
            })
        })
        .collect())
}

/// The thread `id` of a proposal as `caller` sees it; `thread_not_found` when it does not exist
/// or the caller sees none of its comments.
async fn find_thread(
    state: &AppState,
    row: &Row,
    id: &str,
    caller: &user::Model,
) -> ApiResult<Loaded> {
    let thread_id = ProposalDiffThreadId::parse(id).map_err(|_| thread_not_found(id))?;
    load(state, row, Some(&thread_id), Some(caller))
        .await?
        .pop()
        .ok_or_else(|| thread_not_found(id))
}

/// A thread's anchor, parsed.
struct Anchor {
    change: ChangeId,
    commit: CommitId,
    side: DiffSide,
    path: RepoPathBuf,
    /// 0-based.
    line: usize,
    version: i32,
}

impl Anchor {
    fn of(thread: &proposal_diff_thread::Model) -> ApiResult<Self> {
        let bad = || ApiError::internal(format!("bad anchor in diff thread {}", thread.id));
        Ok(Self {
            change: ChangeId::try_from_reverse_hex(&thread.change_id).ok_or_else(bad)?,
            commit: rows::commit_id(&thread.original_commit_id)?,
            side: thread.side,
            path: RepoPathBuf::from_internal_string(&thread.file_path).map_err(|_| bad())?,
            line: usize::try_from(thread.line - 1).map_err(|_| bad())?,
            version: thread.original_revision_version,
        })
    }

    fn read(&self, commit: &CommitId) -> TextRead {
        TextRead {
            commit: commit.clone(),
            side: self.side,
            path: self.path.clone(),
        }
    }

    /// The line map that positions the anchor at `commit` (none for its own commit).
    fn query(&self, commit: &CommitId) -> Option<LineQuery> {
        (*commit != self.commit).then(|| LineQuery {
            from: self.read(&self.commit),
            to: self.read(commit),
            line: self.line,
        })
    }
}

/// Where a thread is at one revision.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Status {
    /// At this commit and 0-based line.
    Current(CommitId, usize),
    Outdated(OutdatedReason),
}

/// A thread positioned at a revision.
struct Placement {
    status: Status,
    addressed_in: Option<i32>,
}

/// Stacks and line maps of a proposal's revisions, computed once per request within its
/// [`Budget`].
struct Positioner<'a> {
    snapshot: &'a Snapshot,
    budget: Budget,
    /// Oldest first.
    revisions: Vec<proposal_revision::Model>,
    merged: Vec<proposal_merge_group::Model>,
    /// `None`: the stack cannot be read.
    stacks: HashMap<i32, Option<Arc<Stack>>>,
    merged_stacks: HashMap<String, Option<Arc<Stack>>>,
    maps: HashMap<LineQuery, Mapped>,
    /// Line maps left to compute.
    maps_left: usize,
}

impl<'a> Positioner<'a> {
    async fn new(
        state: &AppState,
        snapshot: &'a Snapshot,
        row: &Row,
        revisions: Vec<proposal_revision::Model>,
    ) -> ApiResult<Self> {
        let merged = rows::groups(&state.db, &row.proposal.id)
            .await?
            .into_iter()
            .filter(|group| group.state == ProposalGroupState::Merged)
            .collect();
        Ok(Self {
            snapshot,
            budget: Budget::new(snapshot),
            revisions,
            merged,
            stacks: HashMap::new(),
            merged_stacks: HashMap::new(),
            maps: HashMap::new(),
            maps_left: MAX_LINE_MAPS,
        })
    }

    fn revision(&self, version: i32) -> ApiResult<&proposal_revision::Model> {
        self.revisions
            .iter()
            .find(|revision| revision.version == version)
            .ok_or_else(|| ApiError::internal(format!("revision {version} is gone")))
    }

    /// Whether the stack of revision `version` is loaded or may still be: takes one of the
    /// budget's stacks for a stack not loaded yet.
    fn reserve(&mut self, version: i32) -> bool {
        self.stacks.contains_key(&version) || self.budget.take_stack()
    }

    /// The stack of revision `version`; `None` when it cannot be read.
    async fn stack(&mut self, version: i32) -> ApiResult<Option<Arc<Stack>>> {
        if let Some(stack) = self.stacks.get(&version) {
            return Ok(stack.clone());
        }
        let revision = self.revision(version)?;
        let base = rows::commit_id(&revision.base_commit_id)?;
        let head = rows::commit_id(&revision.head_commit_id)?;
        let stack = self
            .budget
            .stack(self.snapshot, &base, &head)
            .await?
            .map(Arc::new);
        self.stacks.insert(version, stack.clone());
        Ok(stack)
    }

    /// The commit of `change` at revision `version`: in a group that had landed by then (for a
    /// squashed group, the squash commit, which holds every change of it), else in its stack.
    /// A landed group comes first: after a final squash, a kept source bookmark still reaches
    /// the original commits. A stack that cannot be read holds no change.
    async fn commit_at(&mut self, version: i32, change: &ChangeId) -> ApiResult<Option<CommitId>> {
        let op_seq = self.revision(version)?.op_seq;
        let hex = change.reverse_hex();
        let landed: Vec<(String, bool, String, String)> = self
            .merged
            .iter()
            .filter(|group| group.merged_op_seq.is_some_and(|seq| seq <= op_seq))
            .filter(|group| {
                group
                    .merged_change_ids
                    .as_ref()
                    .and_then(|ids| ids.as_array())
                    .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some(&hex)))
            })
            .filter_map(|group| {
                Some((
                    group.id.to_string(),
                    group.merge_strategy == Some(ProposalMergeStrategy::Squash),
                    group.merged_base_commit_id.clone()?,
                    group.merged_head_commit_id.clone()?,
                ))
            })
            .collect();
        for (id, squashed, base, head) in landed {
            if squashed {
                return Ok(Some(rows::commit_id(&head)?));
            }
            let stack = match self.merged_stacks.get(&id) {
                Some(stack) => stack.clone(),
                None => {
                    let (base, head) = (rows::commit_id(&base)?, rows::commit_id(&head)?);
                    let stack = self
                        .budget
                        .stack(self.snapshot, &base, &head)
                        .await?
                        .map(Arc::new);
                    self.merged_stacks.insert(id, stack.clone());
                    stack
                }
            };
            if let Some(commit) = stack.and_then(|stack| stack.commit_of(change).cloned()) {
                return Ok(Some(commit));
            }
        }
        Ok(self
            .stack(version)
            .await?
            .and_then(|stack| stack.commit_of(change).cloned()))
    }

    /// Computes the line maps of `queries` not computed yet, in one job, as far as the budget's
    /// line maps go.
    async fn map(&mut self, queries: impl IntoIterator<Item = LineQuery>) -> ApiResult<()> {
        let mut seen = HashSet::new();
        let missing: Vec<LineQuery> = queries
            .into_iter()
            .filter(|query| !self.maps.contains_key(query) && seen.insert(query.clone()))
            .take(self.maps_left)
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        self.maps_left -= missing.len();
        let mapped = self
            .budget
            .run(self.snapshot.map_lines(missing.clone(), TEXT_CACHE_BYTES))
            .await?;
        self.maps.extend(missing.into_iter().zip(mapped));
        Ok(())
    }

    /// Where `anchor` is at `commit` (its change's commit at some revision, `None`: none), from
    /// line maps already computed; `None` when its line map was not computed.
    fn status(&self, anchor: &Anchor, commit: Option<&CommitId>) -> Option<Status> {
        let Some(commit) = commit else {
            return Some(Status::Outdated(OutdatedReason::AnchorLost));
        };
        let Some(query) = anchor.query(commit) else {
            return Some(Status::Current(commit.clone(), anchor.line));
        };
        Some(match self.maps.get(&query)? {
            Mapped::Line(line) => Status::Current(commit.clone(), *line),
            Mapped::Gone => Status::Outdated(OutdatedReason::Rewritten),
            Mapped::Unreadable => Status::Outdated(OutdatedReason::TooLarge),
        })
    }

    /// Positions `anchors` (none younger than `at`) at revision `at`.
    async fn place(&mut self, anchors: &[Anchor], at: i32) -> ApiResult<Vec<Placement>> {
        let mut commits = Vec::with_capacity(anchors.len());
        for anchor in anchors {
            commits.push(self.commit_at(at, &anchor.change).await?);
        }
        let queries: Vec<LineQuery> = anchors
            .iter()
            .zip(&commits)
            .filter_map(|(anchor, commit)| anchor.query(commit.as_ref()?))
            .collect();
        if queries.len() > self.maps_left {
            return Err(ApiError::internal(format!(
                "{} threads are more than {MAX_LINE_MAPS} line maps",
                queries.len()
            )));
        }
        self.map(queries).await?;
        let statuses = anchors
            .iter()
            .zip(&commits)
            .map(|(anchor, commit)| {
                self.status(anchor, commit.as_ref())
                    .ok_or_else(|| ApiError::internal("a line map is missing"))
            })
            .collect::<ApiResult<Vec<Status>>>()?;
        // The revisions between each outdated thread's own and `at`, as far as the budget goes.
        let history = match self.history(anchors, &statuses, at).await {
            Ok(history) => history,
            Err(err) if timed_out(&err) => anchors.iter().map(|_| None).collect(),
            Err(err) => return Err(err),
        };
        Ok(statuses
            .into_iter()
            .zip(history)
            .map(|(status, addressed_in)| Placement {
                addressed_in: match status {
                    Status::Current(..) => None,
                    Status::Outdated(_) => addressed_in,
                },
                status,
            })
            .collect())
    }

    /// The first revision after each outdated anchor's own and before `at` where it was
    /// outdated, `at` when there is none; `None` for an anchor that is current, or whose search
    /// the budget cut short.
    async fn history(
        &mut self,
        anchors: &[Anchor],
        statuses: &[Status],
        at: i32,
    ) -> ApiResult<Vec<Option<i32>>> {
        // Per anchor, its commit at the revisions in between, oldest first, and whether all
        // of them were looked at.
        let mut steps: Vec<(Vec<(i32, Option<CommitId>)>, bool)> =
            Vec::with_capacity(anchors.len());
        for (anchor, status) in anchors.iter().zip(statuses) {
            let mut found = Vec::new();
            let mut complete = true;
            if matches!(status, Status::Outdated(_)) {
                let versions: Vec<i32> = self
                    .revisions
                    .iter()
                    .map(|revision| revision.version)
                    .filter(|version| *version > anchor.version && *version < at)
                    .collect();
                for version in versions {
                    if !self.reserve(version) {
                        complete = false;
                        break;
                    }
                    found.push((version, self.commit_at(version, &anchor.change).await?));
                }
            }
            steps.push((found, complete));
        }
        let queries: Vec<LineQuery> = anchors
            .iter()
            .zip(&steps)
            .flat_map(|(anchor, (found, _))| {
                found
                    .iter()
                    .filter_map(|(_, commit)| anchor.query(commit.as_ref()?))
            })
            .collect();
        self.map(queries).await?;
        Ok(anchors
            .iter()
            .zip(statuses)
            .zip(steps)
            .map(|((anchor, status), (found, complete))| {
                if !matches!(status, Status::Outdated(_)) {
                    return None;
                }
                for (version, commit) in &found {
                    match self.status(anchor, commit.as_ref())? {
                        Status::Current(..) => {}
                        Status::Outdated(_) => return Some(*version),
                    }
                }
                complete.then_some(at)
            })
            .collect())
    }
}

fn comment_view(
    comment: &proposal_diff_comment::Model,
    names: &HashMap<UserId, String>,
    can_delete: bool,
) -> DiffComment {
    DiffComment {
        id: comment.id.to_string(),
        thread_id: comment.thread_id.to_string(),
        author: names.get(&comment.author_id).cloned().unwrap_or_default(),
        body: comment.body.clone(),
        pending: comment.is_pending,
        review_id: comment.review_id.as_ref().map(ToString::to_string),
        can_delete,
        created_at: comment.created_at,
        updated_at: comment.updated_at,
    }
}

/// The threads of `loaded`, positioned at revision `at`, for `viewer`.
async fn render(
    state: &AppState,
    positioner: &mut Positioner<'_>,
    loaded: Vec<Loaded>,
    at: i32,
    viewer: &Viewer,
) -> ApiResult<Vec<DiffThread>> {
    let loaded: Vec<Loaded> = loaded
        .into_iter()
        .filter(|loaded| loaded.thread.original_revision_version <= at)
        .collect();
    let anchors = loaded
        .iter()
        .map(|loaded| Anchor::of(&loaded.thread))
        .collect::<ApiResult<Vec<_>>>()?;
    let placements = positioner.place(&anchors, at).await?;
    views(state, loaded, placements, at, viewer).await
}

/// Who sees threads: a user, or a visitor.
struct Viewer {
    id: Option<UserId>,
    maintains: bool,
}

impl Viewer {
    async fn of(
        state: &AppState,
        project_id: &ProjectId,
        user: Option<&user::Model>,
    ) -> ApiResult<Self> {
        Ok(Self {
            id: user.map(|user| user.id.clone()),
            maintains: projects::maintains(&state.db, project_id, user).await?,
        })
    }

    fn can_delete(&self, comment: &proposal_diff_comment::Model) -> bool {
        self.maintains || self.id.as_ref() == Some(&comment.author_id)
    }
}

/// The threads of `loaded` with their `placements` at revision `at`.
async fn views(
    state: &AppState,
    loaded: Vec<Loaded>,
    placements: Vec<Placement>,
    at: i32,
    viewer: &Viewer,
) -> ApiResult<Vec<DiffThread>> {
    let user_ids: Vec<UserId> = loaded
        .iter()
        .flat_map(|loaded| {
            loaded
                .comments
                .iter()
                .map(|comment| comment.author_id.clone())
                .chain(loaded.thread.resolved_by_id.clone())
                .chain(loaded.starter.clone())
        })
        .collect();
    let names = service::usernames(state, user_ids).await?;
    Ok(loaded
        .into_iter()
        .zip(placements)
        .map(|(loaded, placement)| {
            let thread = &loaded.thread;
            let (position, outdated) = match placement.status {
                Status::Current(commit, line) => (
                    Some(ThreadPosition {
                        commit_id: commit.hex(),
                        line: saturating_i64(line + 1),
                    }),
                    None,
                ),
                Status::Outdated(reason) => (None, Some(reason)),
            };
            DiffThread {
                id: thread.id.to_string(),
                change_id: thread.change_id.clone(),
                file_path: thread.file_path.clone(),
                side: thread.side,
                line: i64::from(thread.line),
                original_commit_id: thread.original_commit_id.clone(),
                original_revision: i64::from(thread.original_revision_version),
                revision: i64::from(at),
                position,
                outdated,
                addressed_in: placement.addressed_in.map(i64::from),
                starter: loaded
                    .starter
                    .as_ref()
                    .and_then(|id| names.get(id).cloned())
                    .unwrap_or_default(),
                resolved: thread.resolved_at.is_some(),
                resolved_by: thread
                    .resolved_by_id
                    .as_ref()
                    .and_then(|id| names.get(id).cloned()),
                resolved_at: thread.resolved_at,
                created_at: thread.created_at,
                comments: loaded
                    .comments
                    .iter()
                    .map(|comment| comment_view(comment, &names, viewer.can_delete(comment)))
                    .collect(),
            }
        })
        .collect())
}

/// The threads of proposal `#number` that `caller` sees, positioned at revision `revision`
/// (default: the latest), with per-file counts.
pub async fn list<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
    revision: Option<i64>,
) -> ApiResult<DiffThreads> {
    let caller = caller.into();
    Ok(list_positioned(state, caller, path, number, revision, None)
        .await?
        .data)
}

/// The threads of proposal `#number` that `caller` sees, positioned at the latest revision, with
/// their lines on the old and new sides of the combined diff `from..to` (hex commit IDs).
pub async fn list_range<'a>(
    state: &AppState,
    caller: impl Into<Option<&'a user::Model>>,
    path: &ProjectPath,
    number: i32,
    from: &str,
    to: &str,
) -> ApiResult<RangeThreads> {
    let caller = caller.into();
    let ranges = ranges::of(state, path, number, from, to).await?;
    list_positioned(state, caller, path, number, None, Some(ranges)).await
}

async fn list_positioned(
    state: &AppState,
    caller: Option<&user::Model>,
    path: &ProjectPath,
    number: i32,
    revision: Option<i64>,
    ranges: Option<Vec<CommitRange>>,
) -> ApiResult<RangeThreads> {
    let ctx = context(state, path, number).await?;
    let revisions = rows::revisions(&state.db, &ctx.row.proposal.id).await?;
    let at = match revision {
        Some(version) => Some(
            revisions
                .iter()
                .find(|revision| i64::from(revision.version) == version)
                .map(|revision| revision.version)
                .ok_or_else(|| {
                    ApiError::not_found(
                        "revision_not_found",
                        format!("proposal #{number} has no revision {version}"),
                    )
                })?,
        ),
        None => revisions.last().map(|revision| revision.version),
    };
    let Some(at) = at else {
        return Ok(RangeThreads {
            data: DiffThreads {
                revision: None,
                threads: Vec::new(),
                files: Vec::new(),
            },
            lines: Vec::new(),
        });
    };
    let loaded = load(state, &ctx.row, None, caller).await?;
    let mut positioner = Positioner::new(state, &ctx.snapshot, &ctx.row, revisions).await?;
    let viewer = Viewer::of(state, &ctx.target.row.id, caller).await?;
    let threads = render(state, &mut positioner, loaded, at, &viewer).await?;
    let lines = match ranges {
        Some(ranges) => project_range_lines(&mut positioner, &threads, ranges).await?,
        None => Vec::new(),
    };
    let mut files: BTreeMap<&str, FileThreads> = BTreeMap::new();
    for thread in &threads {
        let file = files
            .entry(&thread.file_path)
            .or_insert_with(|| FileThreads {
                file_path: thread.file_path.clone(),
                threads: 0,
                unresolved: 0,
            });
        file.threads += 1;
        file.unresolved += i64::from(!thread.resolved);
    }
    let files = files.into_values().collect();
    Ok(RangeThreads {
        data: DiffThreads {
            revision: Some(i64::from(at)),
            threads,
            files,
        },
        lines,
    })
}

/// Converts each anchor commit's coordinates to the combined diff of `ranges`. A changed/removed
/// line stays available as a file-level thread, rather than appearing on an unrelated line, as does
/// one on the old side of a diff that starts from no single commit.
async fn project_range_lines(
    positioner: &mut Positioner<'_>,
    threads: &[DiffThread],
    ranges: Vec<CommitRange>,
) -> ApiResult<Vec<RangeThreadLine>> {
    let (_, head) = ranges.last().expect("a combined diff has a range").clone();
    let old = threads.iter().any(|thread| thread.side == DiffSide::Old);
    let base = if old {
        let base = positioner.snapshot.combined_base(ranges);
        match positioner.budget.run(base).await {
            Err(error) if timed_out(&error) => None,
            base => base?,
        }
    } else {
        None
    };
    let queries: Vec<_> = threads
        .iter()
        .filter_map(|thread| {
            let current = thread.position.as_ref()?;
            let path = RepoPathBuf::from_internal_string(&thread.file_path).ok()?;
            let target = if thread.side == DiffSide::Old {
                base.as_ref()?
            } else {
                &head
            };
            Some((
                thread,
                LineQuery {
                    from: TextRead {
                        commit: CommitId::try_from_hex(&current.commit_id)?,
                        side: thread.side,
                        path: path.clone(),
                    },
                    to: TextRead {
                        commit: target.clone(),
                        side: DiffSide::New,
                        path,
                    },
                    line: usize::try_from(current.line.checked_sub(1)?).ok()?,
                },
            ))
        })
        .collect();
    if let Err(error) = positioner
        .map(
            queries
                .iter()
                .filter(|(_, q)| q.from != q.to)
                .map(|(_, q)| q.clone()),
        )
        .await
        && !timed_out(&error)
    {
        return Err(error);
    }
    Ok(queries
        .into_iter()
        .filter_map(|(thread, query)| {
            let line = if query.from == query.to {
                query.line
            } else if let Some(Mapped::Line(line)) = positioner.maps.get(&query) {
                *line
            } else {
                return None;
            };
            Some(RangeThreadLine {
                thread_id: thread.id.clone(),
                line: i64::try_from(line).ok()?.checked_add(1)?,
            })
        })
        .collect())
}

/// Thread `id` as `caller` sees it, positioned at the latest revision of `positioner`.
async fn latest_view(
    state: &AppState,
    positioner: &mut Positioner<'_>,
    ctx: &Context,
    id: &ProposalDiffThreadId,
    caller: &user::Model,
) -> ApiResult<DiffThread> {
    let at = positioner
        .revisions
        .last()
        .map(|revision| revision.version)
        .ok_or_else(|| ApiError::internal("a thread exists on a proposal without revisions"))?;
    let loaded = load(state, &ctx.row, Some(id), Some(caller)).await?;
    let viewer = Viewer::of(state, &ctx.target.row.id, Some(caller)).await?;
    render(state, positioner, loaded, at, &viewer)
        .await?
        .pop()
        .ok_or_else(|| thread_not_found(&id.to_string()))
}

/// Opens a thread on a line of a commit's diff with its first comment (see the module
/// documentation for the anchor).
pub async fn create(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    input: NewThread,
) -> ApiResult<DiffThread> {
    let text_body = comment_body(&input.body)?;
    let commit = CommitId::try_from_hex(&input.commit_id).ok_or_else(|| {
        ApiError::bad_request(
            "bad_commit_id",
            format!("{:?} is not a commit ID", input.commit_id),
        )
    })?;
    let change = rows::change_id(&input.change_id).ok_or_else(|| {
        ApiError::bad_request(
            "bad_change_id",
            format!("{:?} is not a change ID in reverse hex", input.change_id),
        )
    })?;
    let file_path = RepoPathBuf::from_internal_string(&input.file_path)
        .ok()
        .filter(|path| !path.is_root())
        .ok_or_else(|| {
            ApiError::bad_request(
                "bad_path",
                format!("{:?} is not a file path", input.file_path),
            )
        })?;
    let line = usize::try_from(input.line)
        .ok()
        .filter(|line| *line >= 1)
        .ok_or_else(|| bad_line(format!("line {} is not a line number", input.line)))?;

    let ctx = context(state, path, number).await?;
    if input.pending {
        service::ensure_mutable(&ctx.row, true)?;
    }
    let revisions = rows::revisions(&state.db, &ctx.row.proposal.id).await?;
    let versions: Vec<i32> = revisions
        .iter()
        .rev()
        .map(|revision| revision.version)
        .collect();
    let mut positioner = Positioner::new(state, &ctx.snapshot, &ctx.row, revisions).await?;
    // The newest revision whose stack holds the commit, among the newest the budget reaches.
    let mut found = None;
    for version in versions {
        if !positioner.reserve(version) {
            break;
        }
        let Some(stack) = positioner.stack(version).await? else {
            continue;
        };
        if let Some(index) = stack.index_of(&commit) {
            found = Some((version, stack, index));
            break;
        }
    }
    let (version, stack, index) = found.ok_or_else(|| {
        ApiError::bad_request(
            "unknown_commit",
            format!(
                "commit {} is in no revision of proposal #{number} (of its newest \
                 {MAX_REQUEST_STACKS} that can be read)",
                input.commit_id
            ),
        )
    })?;
    if stack.commits()[index].change_id != change {
        return Err(ApiError::bad_request(
            "bad_change_id",
            format!(
                "commit {} is not a commit of change {}",
                input.commit_id, input.change_id
            ),
        ));
    }
    let read = TextRead {
        commit: commit.clone(),
        side: input.side,
        path: file_path.clone(),
    };
    let text = positioner
        .budget
        .run(ctx.snapshot.file_texts(vec![read]))
        .await?
        .pop()
        .ok_or_else(|| ApiError::internal("a text read gave nothing"))?;
    let text = match text {
        FileText::Text(text) => text,
        FileText::Binary => return Err(bad_line(format!("{} is binary", input.file_path))),
        FileText::TooLarge => {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "file_too_large",
                format!("{} is too large to comment on", input.file_path),
            ));
        }
    };
    let lines = line_count(&text);
    if line > lines {
        return Err(bad_line(format!(
            "{} has {lines} lines on the {} side, not {line}",
            input.file_path,
            input.side.as_str()
        )));
    }
    let (anchor_change, anchor_commit, anchor_line) = match input.side {
        DiffSide::New => {
            match positioner
                .budget
                .run(
                    ctx.snapshot
                        .line_origin(stack.base(), &commit, &file_path, text, line - 1),
                )
                .await?
            {
                // One that landed before is no part of the stack.
                Some((origin, origin_line)) => match stack.index_of(&origin) {
                    Some(index) => (
                        stack.commits()[index].change_id.clone(),
                        origin,
                        origin_line + 1,
                    ),
                    None => (change, commit, line),
                },
                None => (change, commit, line),
            }
        }
        DiffSide::Old => (change, commit, line),
    };
    let anchor_line =
        i32::try_from(anchor_line).map_err(|_| bad_line("the line is too far down"))?;

    let now = Utc::now();
    let thread_id = ProposalDiffThreadId::new();
    let txn = projects::write_txn(state).await?;
    proposal_diff_thread::ActiveModel {
        id: Set(thread_id.clone()),
        proposal_id: Set(ctx.row.proposal.id.clone()),
        change_id: Set(anchor_change.reverse_hex()),
        file_path: Set(input.file_path.clone()),
        side: Set(input.side),
        line: Set(anchor_line),
        original_commit_id: Set(anchor_commit.hex()),
        original_revision_version: Set(version),
        resolved_at: Set(None),
        resolved_by_id: Set(None),
        created_at: Set(now),
    }
    .insert(&txn)
    .await?;
    new_comment(&thread_id, caller, text_body, input.pending, now)
        .insert(&txn)
        .await?;
    check_room(&txn, &ctx.row.proposal.id, &caller.id).await?;
    txn.commit().await?;
    tracing::info!(
        user = %caller.id,
        project = %ctx.target.row.id,
        proposal = number,
        thread = %thread_id,
        "diff thread opened"
    );
    // It has a budget of its own, and an answer without it: the thread is there, and an error would
    // have its author open it again.
    positioner.budget = Budget::new(&ctx.snapshot);
    match latest_view(state, &mut positioner, &ctx, &thread_id, caller).await {
        Err(err) if timed_out(&err) => {
            let loaded = load(state, &ctx.row, Some(&thread_id), Some(caller)).await?;
            let line = usize::try_from(anchor_line - 1).unwrap_or(0);
            let placed = Placement {
                status: Status::Current(anchor_commit, line),
                addressed_in: None,
            };
            let viewer = Viewer::of(state, &ctx.target.row.id, Some(caller)).await?;
            views(state, loaded, vec![placed], version, &viewer)
                .await?
                .pop()
                .ok_or_else(|| thread_not_found(&thread_id.to_string()))
        }
        view => view,
    }
}

fn new_comment(
    thread_id: &ProposalDiffThreadId,
    caller: &user::Model,
    body: String,
    pending: bool,
    now: DateTime<Utc>,
) -> proposal_diff_comment::ActiveModel {
    proposal_diff_comment::ActiveModel {
        id: Set(ProposalDiffCommentId::new()),
        thread_id: Set(thread_id.clone()),
        author_id: Set(caller.id.clone()),
        review_id: Set(None),
        is_pending: Set(pending),
        body: Set(body),
        created_at: Set(now),
        updated_at: Set(now),
    }
}

/// Replies to thread `thread_id`.
pub async fn reply(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    thread_id: &str,
    input: NewComment,
) -> ApiResult<DiffComment> {
    let text_body = comment_body(&input.body)?;
    let ctx = context(state, path, number).await?;
    if input.pending {
        service::ensure_mutable(&ctx.row, true)?;
    }
    let loaded = find_thread(state, &ctx.row, thread_id, caller).await?;
    let txn = projects::write_txn(state).await?;
    if !lock_thread(&txn, &loaded.thread.id).await? {
        return Err(thread_not_found(thread_id));
    }
    let comment = new_comment(
        &loaded.thread.id,
        caller,
        text_body,
        input.pending,
        Utc::now(),
    )
    .insert(&txn)
    .await?;
    check_room(&txn, &ctx.row.proposal.id, &caller.id).await?;
    txn.commit().await?;
    let names = HashMap::from([(caller.id.clone(), caller.username.clone())]);
    Ok(comment_view(&comment, &names, true))
}

/// The comment `comment_id` of thread `thread_id`, as `caller` sees it.
async fn find_comment(
    state: &AppState,
    ctx: &Context,
    thread_id: &str,
    comment_id: &str,
    caller: &user::Model,
) -> ApiResult<(Loaded, proposal_diff_comment::Model)> {
    let loaded = find_thread(state, &ctx.row, thread_id, caller).await?;
    let comment = loaded
        .comments
        .iter()
        .find(|comment| comment.id.to_string() == comment_id)
        .cloned()
        .ok_or_else(|| comment_not_found(comment_id))?;
    Ok((loaded, comment))
}

/// Edits the body of the caller's comment.
pub async fn edit_comment(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    thread_id: &str,
    comment_id: &str,
    input: CommentEdit,
) -> ApiResult<DiffComment> {
    let text_body = comment_body(&input.body)?;
    let ctx = context(state, path, number).await?;
    let (_, comment) = find_comment(state, &ctx, thread_id, comment_id, caller).await?;
    if comment.author_id != caller.id {
        return Err(not_allowed("only its author may change a comment"));
    }
    let mut active: proposal_diff_comment::ActiveModel = comment.into();
    active.body = Set(text_body);
    active.updated_at = Set(Utc::now());
    let txn = projects::write_txn(state).await?;
    let comment = active.update(&txn).await.map_err(|err| match err {
        DbErr::RecordNotUpdated => comment_not_found(comment_id),
        err => err.into(),
    })?;
    check_room(&txn, &ctx.row.proposal.id, &caller.id).await?;
    txn.commit().await?;
    let names = HashMap::from([(caller.id.clone(), caller.username.clone())]);
    Ok(comment_view(&comment, &names, true))
}

/// Deletes a comment of the caller, or as a maintainer that of anyone, and the thread with its last
/// comment. The thread's row is
/// locked first and its emptiness is decided after the deletion, in one transaction.
pub async fn delete_comment(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    thread_id: &str,
    comment_id: &str,
) -> ApiResult<DeletedComment> {
    let ctx = context(state, path, number).await?;
    let (loaded, comment) = find_comment(state, &ctx, thread_id, comment_id, caller).await?;
    if !(Viewer::of(state, &ctx.target.row.id, Some(caller)).await?).can_delete(&comment) {
        return Err(not_allowed(
            "only its author or a maintainer may delete a comment",
        ));
    }
    let thread = &loaded.thread.id;
    let txn = projects::write_txn(state).await?;
    if !lock_thread(&txn, thread).await? {
        return Err(thread_not_found(thread_id));
    }
    let deleted = proposal_diff_comment::Entity::delete_many()
        .filter(proposal_diff_comment::Column::Id.eq(comment.id))
        .filter(proposal_diff_comment::Column::ThreadId.eq(thread.clone()))
        .exec(&txn)
        .await?
        .rows_affected;
    if deleted == 0 {
        return Err(comment_not_found(comment_id));
    }
    let left = proposal_diff_comment::Entity::find()
        .filter(proposal_diff_comment::Column::ThreadId.eq(thread.clone()))
        .count(&txn)
        .await?;
    let thread_deleted = left == 0;
    if thread_deleted {
        proposal_diff_thread::Entity::delete_by_id(thread.clone())
            .exec(&txn)
            .await?;
    }
    txn.commit().await?;
    Ok(DeletedComment { thread_deleted })
}

/// Resolves (or with `resolved: false` unresolves) thread `thread_id`.
pub async fn set_resolved(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    thread_id: &str,
    resolved: bool,
) -> ApiResult<DiffThread> {
    let ctx = context(state, path, number).await?;
    let loaded = find_thread(state, &ctx.row, thread_id, caller).await?;
    let allowed = loaded.starter.as_ref() == Some(&caller.id)
        || service::can_edit(state, &ctx.target.row.id, &ctx.row, caller).await?;
    if !allowed {
        return Err(not_allowed(
            "only the proposal's author, the thread's starter, or a maintainer may resolve a thread",
        ));
    }
    if loaded.thread.resolved_at.is_some() != resolved {
        let mut active: proposal_diff_thread::ActiveModel = loaded.thread.clone().into();
        active.resolved_at = Set(resolved.then(Utc::now));
        active.resolved_by_id = Set(resolved.then(|| caller.id.clone()));
        active.update(&state.db).await.map_err(|err| match err {
            DbErr::RecordNotUpdated => thread_not_found(thread_id),
            err => err.into(),
        })?;
    }
    let revisions = rows::revisions(&state.db, &ctx.row.proposal.id).await?;
    let mut positioner = Positioner::new(state, &ctx.snapshot, &ctx.row, revisions).await?;
    latest_view(state, &mut positioner, &ctx, &loaded.thread.id, caller).await
}
