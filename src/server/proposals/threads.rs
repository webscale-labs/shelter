//! Inline diff comment threads of proposals (P6, contract C9): a thread sits on a line of one
//! side of a commit's diff in some revision's stack, is anchored to the change that last touched
//! that line, and is positioned at any revision by following that change.
//!
//! - **Anchor.** A thread on the `new` side of commit `C` (revision `R`, stack `base..head`)
//!   blames the line within `base..C` ([`Snapshot::line_origin`]): it is anchored to the change
//!   of the commit `X` that last changed it, at the line's number in `X`. A line no commit of the
//!   stack touched anchors to `C`'s change, as does a line on the `old` side (the merge of `C`'s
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
//!   comment; a comment is edited or deleted by its author only, and deleting the last one
//!   deletes the thread. Replies and deletions of one thread are serialized (each locks the
//!   thread's row first), and whether the thread is empty is decided after the deletion, so a
//!   reply is never lost to a concurrent deletion. A pending comment (`is_pending`, no review)
//!   is part of its author's review in progress: only its author sees it (other users' pending
//!   comments are never loaded), and a thread none of whose comments the caller sees does not
//!   exist for them. Submitting a review (P6a) attaches the pending comments.
//! - **Resolve.** The proposal's author, the thread's starter (author of its first comment), or
//!   a maintainer ([`can_maintain`]) resolves and unresolves a thread.
//! - **Bounds.** A proposal has at most [`MAX_THREADS`] threads, and its diff comments' bodies
//!   total at most [`MAX_COMMENT_BYTES`] (`409 thread_limit` / `comment_limit`). A request's jj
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
    EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, TransactionTrait,
};
use serde::Deserialize;
use treat::ErrorCode;
use treat::axum::http::StatusCode;
use treat::extract::Extract;

use super::rows;
use super::rows::{Row, db_err};
use super::stack;
use super::stack::Stack;
use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::{
    project, proposal_diff_comment, proposal_diff_thread, proposal_merge_group, proposal_revision,
    user,
};
use crate::server::enums::{DiffSide, ProposalGroupState, ProposalMergeStrategy};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::reads;
use crate::server::repo::annotate::{FileText, LineQuery, Mapped, TextRead, line_count};
use crate::server::repo::job::JobError;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProposalDiffCommentId, ProposalDiffThreadId, ProposalId, UserId};

/// Largest comment body, in bytes.
pub const MAX_BODY_BYTES: usize = 64 * 1024;
/// Most threads of one proposal.
pub const MAX_THREADS: u64 = 1_000;
/// Most bytes of the bodies of one proposal's diff comments together (as the database counts
/// text length: characters).
pub const MAX_COMMENT_BYTES: i64 = 16 << 20;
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
            Err(err) if matches!(err.code, "object_not_found" | "stack_too_large") => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// Whether `err` is a deadline that passed.
pub(super) fn timed_out(err: &ApiError) -> bool {
    err.code == "timeout"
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
    project: project::Model,
    snapshot: Snapshot,
    row: Row,
}

async fn context(state: &AppState, path: &ProjectPath, number: i32) -> ApiResult<Context> {
    let project = project::Entity::find()
        .filter(project::Column::Path.eq(path.as_str()))
        .one(&state.db)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::not_found("project_not_found", format!("project {path} not found"))
        })?;
    let snapshot = state.registry.snapshot(path, None).await?;
    let row = rows::by_number(&state.db, &project.id, number)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            ApiError::not_found(
                "proposal_not_found",
                format!("proposal #{number} not found in {path}"),
            )
        })?;
    Ok(Context {
        project,
        snapshot,
        row,
    })
}

fn not_allowed(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "not_allowed", message)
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

fn body(text: &str) -> ApiResult<String> {
    if text.trim().is_empty() {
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

fn stored_commit(hex: &str) -> ApiResult<CommitId> {
    CommitId::try_from_hex(hex)
        .ok_or_else(|| ApiError::internal(format!("bad commit ID {hex:?} in a proposal row")))
}

/// The revisions of a proposal, oldest first.
async fn revisions(state: &AppState, row: &Row) -> ApiResult<Vec<proposal_revision::Model>> {
    proposal_revision::Entity::find()
        .filter(proposal_revision::Column::ProposalId.eq(row.proposal.id.clone()))
        .order_by_asc(proposal_revision::Column::Version)
        .all(&state.db)
        .await
        .map_err(db_err)
}

/// Fails once the threads or the diff comment bytes of `proposal_id` are over their bounds
/// ([`MAX_THREADS`], [`MAX_COMMENT_BYTES`]). Runs in the transaction that added to them, after
/// the addition, so dropping the transaction undoes it.
async fn check_room<C: ConnectionTrait>(db: &C, proposal_id: &ProposalId) -> ApiResult<()> {
    let threads: Vec<ProposalDiffThreadId> = proposal_diff_thread::Entity::find()
        .select_only()
        .column(proposal_diff_thread::Column::Id)
        .filter(proposal_diff_thread::Column::ProposalId.eq(proposal_id.clone()))
        .into_tuple()
        .all(db)
        .await
        .map_err(db_err)?;
    if threads.len() as u64 > MAX_THREADS {
        return Err(ApiError::conflict(
            "thread_limit",
            format!("a proposal has at most {MAX_THREADS} diff threads"),
        ));
    }
    let bytes: Option<i64> = proposal_diff_comment::Entity::find()
        .select_only()
        .column_as(Expr::cust("COALESCE(SUM(LENGTH(body)), 0)"), "bytes")
        .filter(proposal_diff_comment::Column::ThreadId.is_in(threads))
        .into_tuple()
        .one(db)
        .await
        .map_err(db_err)?;
    if bytes.unwrap_or(0) > MAX_COMMENT_BYTES {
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
        .await
        .map_err(db_err)?
        .rows_affected;
    Ok(locked > 0)
}

/// Usernames by user ID.
async fn usernames(
    state: &AppState,
    ids: impl IntoIterator<Item = UserId>,
) -> ApiResult<HashMap<UserId, String>> {
    super::reviews::usernames(state, ids.into_iter().collect::<HashSet<_>>()).await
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
    caller: &user::Model,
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
        .await
        .map_err(db_err)?;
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
        .await
        .map_err(db_err)?;
    for (thread, author) in authors {
        starters.entry(thread).or_insert(author);
    }
    let mut comments: HashMap<ProposalDiffThreadId, Vec<proposal_diff_comment::Model>> =
        HashMap::new();
    for comment in proposal_diff_comment::Entity::find()
        .filter(proposal_diff_comment::Column::ThreadId.is_in(ids))
        .filter(
            Condition::any()
                .add(proposal_diff_comment::Column::IsPending.eq(false))
                .add(proposal_diff_comment::Column::AuthorId.eq(caller.id.clone())),
        )
        .order_by_asc(proposal_diff_comment::Column::CreatedAt)
        .order_by_asc(proposal_diff_comment::Column::Id)
        .all(&state.db)
        .await
        .map_err(db_err)?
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
    load(state, row, Some(&thread_id), caller)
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
            commit: stored_commit(&thread.original_commit_id)?,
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
            .await
            .map_err(db_err)?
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
        let base = stored_commit(&revision.base_commit_id)?;
        let head = stored_commit(&revision.head_commit_id)?;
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
                return Ok(Some(stored_commit(&head)?));
            }
            let stack = match self.merged_stacks.get(&id) {
                Some(stack) => stack.clone(),
                None => {
                    let (base, head) = (stored_commit(&base)?, stored_commit(&head)?);
                    let stack = self
                        .budget
                        .stack(self.snapshot, &base, &head)
                        .await?
                        .map(Arc::new);
                    self.merged_stacks.insert(id, stack.clone());
                    stack
                }
            };
            if let Some(commit) = stack.and_then(|stack| find_change(&stack, change)) {
                return Ok(Some(commit));
            }
        }
        Ok(self
            .stack(version)
            .await?
            .and_then(|stack| find_change(&stack, change)))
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
                    .ok_or_else(|| ApiError::internal("a line map is missing".to_owned()))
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

/// The commit of `change` in `stack`; the newest one for a divergent change.
fn find_change(stack: &Stack, change: &ChangeId) -> Option<CommitId> {
    stack
        .commits()
        .iter()
        .rev()
        .find(|commit| commit.change_id == *change)
        .map(|commit| commit.commit_id.clone())
}

fn comment_view(
    comment: &proposal_diff_comment::Model,
    names: &HashMap<UserId, String>,
) -> DiffComment {
    DiffComment {
        id: comment.id.to_string(),
        thread_id: comment.thread_id.to_string(),
        author: names.get(&comment.author_id).cloned().unwrap_or_default(),
        body: comment.body.clone(),
        pending: comment.is_pending,
        review_id: comment.review_id.as_ref().map(ToString::to_string),
        created_at: comment.created_at,
        updated_at: comment.updated_at,
    }
}

/// The threads of `loaded`, positioned at revision `at`.
async fn render(
    state: &AppState,
    positioner: &mut Positioner<'_>,
    loaded: Vec<Loaded>,
    at: i32,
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
    let names = usernames(state, user_ids).await?;
    Ok(loaded
        .into_iter()
        .zip(placements)
        .map(|(loaded, placement)| {
            let thread = &loaded.thread;
            let (position, outdated) = match placement.status {
                Status::Current(commit, line) => (
                    Some(ThreadPosition {
                        commit_id: commit.hex(),
                        line: line as i64 + 1,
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
                    .map(|comment| comment_view(comment, &names))
                    .collect(),
            }
        })
        .collect())
}

/// The threads of proposal `#number` that `caller` sees, positioned at revision `revision`
/// (default: the latest), with per-file counts.
pub async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    revision: Option<i64>,
) -> ApiResult<DiffThreads> {
    Ok(list_positioned(state, caller, path, number, revision, None)
        .await?
        .data)
}

async fn list_positioned(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    revision: Option<i64>,
    range: Option<(&CommitId, &CommitId)>,
) -> ApiResult<RangeThreads> {
    let ctx = context(state, path, number).await?;
    let revisions = revisions(state, &ctx.row).await?;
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
    let threads = render(state, &mut positioner, loaded, at).await?;
    let lines = match range {
        Some((base, head)) => project_range_lines(&mut positioner, &threads, base, head).await?,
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

/// Converts each anchor commit's coordinates to the displayed range. A changed/removed line
/// stays available as a file-level thread, rather than appearing on an unrelated line.
async fn project_range_lines(
    positioner: &mut Positioner<'_>,
    threads: &[DiffThread],
    base: &CommitId,
    head: &CommitId,
) -> ApiResult<Vec<RangeThreadLine>> {
    let queries: Vec<_> = threads
        .iter()
        .filter_map(|thread| {
            let current = thread.position.as_ref()?;
            let path = RepoPathBuf::from_internal_string(&thread.file_path).ok()?;
            let target = if thread.side == DiffSide::Old {
                base
            } else {
                head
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
    row: &Row,
    id: &ProposalDiffThreadId,
    caller: &user::Model,
) -> ApiResult<DiffThread> {
    let at = positioner
        .revisions
        .last()
        .map(|revision| revision.version)
        .ok_or_else(|| ApiError::internal("a thread exists on a proposal without revisions"))?;
    let loaded = load(state, row, Some(id), caller).await?;
    render(state, positioner, loaded, at)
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
    let text_body = body(&input.body)?;
    let commit = CommitId::try_from_hex(&input.commit_id).ok_or_else(|| {
        ApiError::bad_request(
            "bad_commit_id",
            format!("{:?} is not a commit ID", input.commit_id),
        )
    })?;
    let change = ChangeId::try_from_reverse_hex(&input.change_id)
        .filter(|id| !id.as_bytes().is_empty())
        .ok_or_else(|| {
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
    let revisions = revisions(state, &ctx.row).await?;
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
        .ok_or_else(|| ApiError::internal("a text read gave nothing".to_owned()))?;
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
                Some((origin, origin_line)) => {
                    let origin_index = stack.index_of(&origin).ok_or_else(|| {
                        ApiError::internal(format!(
                            "blame found commit {} outside the stack",
                            origin.hex()
                        ))
                    })?;
                    (
                        stack.commits()[origin_index].change_id.clone(),
                        origin,
                        origin_line + 1,
                    )
                }
                None => (change, commit, line),
            }
        }
        DiffSide::Old => (change, commit, line),
    };
    let anchor_line =
        i32::try_from(anchor_line).map_err(|_| bad_line("the line is too far down"))?;

    let now = Utc::now();
    let thread_id = ProposalDiffThreadId::new();
    let txn = state.db.begin().await.map_err(db_err)?;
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
    .await
    .map_err(db_err)?;
    new_comment(&thread_id, caller, text_body, input.pending, now)
        .insert(&txn)
        .await
        .map_err(db_err)?;
    check_room(&txn, &ctx.row.proposal.id).await?;
    txn.commit().await.map_err(db_err)?;
    tracing::info!(
        user = %caller.id,
        project = %ctx.project.id,
        proposal = number,
        thread = %thread_id,
        "diff thread opened"
    );
    latest_view(state, &mut positioner, &ctx.row, &thread_id, caller).await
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
    let text_body = body(&input.body)?;
    let ctx = context(state, path, number).await?;
    let loaded = find_thread(state, &ctx.row, thread_id, caller).await?;
    let txn = state.db.begin().await.map_err(db_err)?;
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
    .await
    .map_err(db_err)?;
    check_room(&txn, &ctx.row.proposal.id).await?;
    txn.commit().await.map_err(db_err)?;
    let names = HashMap::from([(caller.id.clone(), caller.username.clone())]);
    Ok(comment_view(&comment, &names))
}

/// The comment `comment_id` of thread `thread_id`, which only its author may change.
async fn own_comment(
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
    if comment.author_id != caller.id {
        return Err(not_allowed("only its author may change a comment"));
    }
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
    let text_body = body(&input.body)?;
    let ctx = context(state, path, number).await?;
    let (_, comment) = own_comment(state, &ctx, thread_id, comment_id, caller).await?;
    let mut active: proposal_diff_comment::ActiveModel = comment.into();
    active.body = Set(text_body);
    active.updated_at = Set(Utc::now());
    let txn = state.db.begin().await.map_err(db_err)?;
    let comment = active.update(&txn).await.map_err(|err| match err {
        DbErr::RecordNotUpdated => comment_not_found(comment_id),
        err => db_err(err),
    })?;
    check_room(&txn, &ctx.row.proposal.id).await?;
    txn.commit().await.map_err(db_err)?;
    let names = HashMap::from([(caller.id.clone(), caller.username.clone())]);
    Ok(comment_view(&comment, &names))
}

/// Deletes the caller's comment, and the thread with its last comment. The thread's row is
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
    let (loaded, comment) = own_comment(state, &ctx, thread_id, comment_id, caller).await?;
    let thread = &loaded.thread.id;
    let txn = state.db.begin().await.map_err(db_err)?;
    if !lock_thread(&txn, thread).await? {
        return Err(thread_not_found(thread_id));
    }
    let deleted = proposal_diff_comment::Entity::delete_many()
        .filter(proposal_diff_comment::Column::Id.eq(comment.id))
        .filter(proposal_diff_comment::Column::ThreadId.eq(thread.clone()))
        .filter(proposal_diff_comment::Column::AuthorId.eq(caller.id.clone()))
        .exec(&txn)
        .await
        .map_err(db_err)?
        .rows_affected;
    if deleted == 0 {
        return Err(comment_not_found(comment_id));
    }
    let left = proposal_diff_comment::Entity::find()
        .filter(proposal_diff_comment::Column::ThreadId.eq(thread.clone()))
        .count(&txn)
        .await
        .map_err(db_err)?;
    let thread_deleted = left == 0;
    if thread_deleted {
        proposal_diff_thread::Entity::delete_by_id(thread.clone())
            .exec(&txn)
            .await
            .map_err(db_err)?;
    }
    txn.commit().await.map_err(db_err)?;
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
    let allowed = ctx.row.proposal.author_id == caller.id
        || loaded.starter.as_ref() == Some(&caller.id)
        || can_maintain(&state.db, &ctx.project.id, caller)
            .await
            .map_err(db_err)?;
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
            err => db_err(err),
        })?;
    }
    let revisions = revisions(state, &ctx.row).await?;
    let mut positioner = Positioner::new(state, &ctx.snapshot, &ctx.row, revisions).await?;
    latest_view(state, &mut positioner, &ctx.row, &loaded.thread.id, caller).await
}

/// The Treat error codes of the API error codes that thread calls return beside the reads'.
const RPC_CODES: [(&str, ErrorCode); 12] = [
    ("bad_body", ErrorCode::new("bad-body")),
    ("bad_change_id", ErrorCode::new("bad-change-id")),
    ("bad_line", ErrorCode::new("bad-line")),
    ("comment_limit", ErrorCode::new("comment-limit")),
    ("comment_not_found", ErrorCode::new("comment-not-found")),
    ("file_too_large", ErrorCode::new("file-too-large")),
    ("not_allowed", ErrorCode::new("not-allowed")),
    ("proposal_not_found", ErrorCode::new("proposal-not-found")),
    ("revision_not_found", ErrorCode::new("revision-not-found")),
    ("thread_limit", ErrorCode::new("thread-limit")),
    ("thread_not_found", ErrorCode::new("thread-not-found")),
    ("unknown_commit", ErrorCode::new("unknown-commit")),
];

fn rpc_error(err: ApiError) -> treat::Error {
    let code = RPC_CODES
        .iter()
        .find(|(code, _)| *code == err.code)
        .map(|(_, code)| *code);
    let error = reads::rpc_error(err);
    match code {
        Some(code) => error.with_code(code),
        None => error,
    }
}

fn number(number: i64) -> ApiResult<i32> {
    i32::try_from(number)
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::not_found("proposal_not_found", format!("no proposal #{number}")))
}

/// The diff threads of proposal `#number` positioned at `revision` (default: the latest), with
/// per-file counts.
#[treat::rpc]
pub async fn proposal_threads(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    revision: Option<i64>,
) -> treat::Result<DiffThreads> {
    async {
        let path = reads::project_path(&path)?;
        list(
            state,
            signed_in.0.0.user(),
            &path,
            self::number(number)?,
            revision,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// Positions visible threads on the old and new sides of a displayed combined diff.
#[treat::rpc]
pub async fn proposal_range_threads(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    from: String,
    to: String,
) -> treat::Result<RangeThreads> {
    async {
        let path = reads::project_path(&path)?;
        let commit = |hex: &str| {
            CommitId::try_from_hex(hex)
                .ok_or_else(|| ApiError::bad_request("bad_commit_id", "invalid diff bound"))
        };
        let (from, to) = (commit(&from)?, commit(&to)?);
        list_positioned(
            state,
            signed_in.0.0.user(),
            &path,
            self::number(number)?,
            None,
            Some((&from, &to)),
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// Opens a diff thread on `line` of `side` of `file_path` in the diff of `commit_id`.
#[treat::rpc(browser)]
pub async fn create_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    change_id: String,
    commit_id: String,
    file_path: String,
    side: DiffSide,
    line: i64,
    body: String,
    pending: bool,
) -> treat::Result<DiffThread> {
    async {
        let path = reads::project_path(&path)?;
        let input = NewThread {
            change_id,
            commit_id,
            file_path,
            side,
            line,
            body,
            pending,
        };
        create(
            state,
            signed_in.0.0.user(),
            &path,
            self::number(number)?,
            input,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// Replies to diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn reply_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    thread_id: String,
    body: String,
    pending: bool,
) -> treat::Result<DiffComment> {
    async {
        let path = reads::project_path(&path)?;
        let input = NewComment { body, pending };
        let number = self::number(number)?;
        reply(
            state,
            signed_in.0.0.user(),
            &path,
            number,
            &thread_id,
            input,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// Edits the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn edit_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    thread_id: String,
    comment_id: String,
    body: String,
) -> treat::Result<DiffComment> {
    async {
        let path = reads::project_path(&path)?;
        let number = self::number(number)?;
        let user = signed_in.0.0.user();
        let input = CommentEdit { body };
        edit_comment(state, user, &path, number, &thread_id, &comment_id, input).await
    }
    .await
    .map_err(rpc_error)
}

/// Deletes the caller's comment `comment_id` of diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn delete_proposal_thread_comment(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    thread_id: String,
    comment_id: String,
) -> treat::Result<DeletedComment> {
    async {
        let path = reads::project_path(&path)?;
        let number = self::number(number)?;
        let user = signed_in.0.0.user();
        delete_comment(state, user, &path, number, &thread_id, &comment_id).await
    }
    .await
    .map_err(rpc_error)
}

/// Resolves or unresolves diff thread `thread_id`.
#[treat::rpc(browser)]
pub async fn resolve_proposal_thread(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    number: i64,
    thread_id: String,
    resolved: bool,
) -> treat::Result<DiffThread> {
    async {
        let path = reads::project_path(&path)?;
        let number = self::number(number)?;
        set_resolved(
            state,
            signed_in.0.0.user(),
            &path,
            number,
            &thread_id,
            resolved,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}
