//! [`Snapshot`]: reads of a project at one operation, with jj's semantics.
//!
//! A snapshot pins one Shelter operation, so every query of a request sees one view. Revisions
//! use jj's revset language and symbol resolution (bookmarks, tags, commit and change ID
//! prefixes). `trunk()` is the project's default bookmark (the root commit when it does not
//! exist), and jj-cli's aliases that make sense without a working copy are defined
//! ([`RevsetContext::new`]). Shortest unique prefixes are computed within the visible commits,
//! which revisions resolve against first, as jj's `revsets.short-prefixes` does. Unlike in jj, a
//! revision that is a full commit ID always means that commit, as in Git, and never a ref with that
//! name. Within a longer revset jj's order holds, refs first, so code writes `commit_id(…)` there.
//!
//! Visibility is the view's heads, as in jj. Every commit the project stores is known to jj
//! (see [`jj_repo`]), so a commit that no ref of the operation reaches is a hidden commit: a full
//! or unambiguous commit ID resolves to it, revsets like `all()` leave it out. This holds for
//! commits of later operations too: at an older operation, a commit pushed afterwards
//! is known but hidden, where jj's `--at-op` would not know it.
//!
//! Each query runs as a [job](super::job). Revset queries stop after
//! [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use futures::StreamExt as _;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::backend::Signature;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::fileset::FilesetExpression;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::revset;
use jj_lib::revset::ExpressionKind;
use jj_lib::revset::ExpressionNode;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetAliasesMap;
use jj_lib::revset::RevsetDiagnostics;
use jj_lib::revset::RevsetEvaluationError;
use jj_lib::revset::RevsetExtensions;
use jj_lib::revset::RevsetParseContext;
use jj_lib::revset::RevsetResolutionError;
use jj_lib::revset::SymbolResolver;
use jj_lib::revset::UserRevsetExpression;
use shelter_proto::pb;
use shelter_proto::refs::is_commit_id_name;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Project;
use crate::server::project::Registry;
use crate::server::repo::jj_repo;
use crate::server::repo::jj_repo::JjRepo;
use crate::server::repo::jj_repo::USER_EMAIL;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::jj_repo::error_chain;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::job;
use crate::server::repo::job::{Cancelled, JobError, MERGES_BUSY};
use crate::server::repo::merges;
use crate::server::storage::{ProjectId, ProjectPath};

/// Revset aliases, extensions and the ID prefix index of one jj repository.
pub struct RevsetContext {
    aliases: RevsetAliasesMap,
    extensions: Arc<RevsetExtensions>,
    id_prefix: IdPrefixContext,
}

impl RevsetContext {
    /// Defines `trunk()` as the bookmark `default_bookmark`, or the root commit if it does not
    /// exist, like jj-cli's `trunk()`, and jj-cli 0.44's default aliases that need no working
    /// copy or remotes: `builtin_immutable_heads()` (without remote bookmarks, which the server
    /// has none of), `immutable_heads()`, `immutable()`, `mutable()`, `visible()`, `hidden()`.
    pub fn new(default_bookmark: &str) -> Self {
        let trunk = format!(
            "latest(bookmarks(exact:{}) | root())",
            revset::format_string(default_bookmark)
        );
        let mut aliases = RevsetAliasesMap::new();
        for (declaration, definition) in [
            ("trunk()", trunk.as_str()),
            ("builtin_immutable_heads()", "trunk() | tags()"),
            ("immutable_heads()", "builtin_immutable_heads()"),
            ("immutable()", "::(immutable_heads() | root())"),
            ("mutable()", "~immutable()"),
            ("visible()", "::visible_heads()"),
            ("hidden()", "~visible()"),
        ] {
            aliases
                .insert(declaration, definition, None)
                .expect("the alias declarations are valid");
        }
        let extensions = Arc::new(RevsetExtensions::new());
        let id_prefix = IdPrefixContext::new(extensions.clone())
            .disambiguate_within(UserRevsetExpression::all());
        Self {
            aliases,
            extensions,
            id_prefix,
        }
    }
}

/// Why a revision or revset could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError {
    /// The revset is not valid syntax, or names an unknown function.
    #[error("invalid revset: {0}")]
    Parse(String),
    /// The revset is valid but cannot be evaluated, like `exactly(x, 1)` of two commits.
    #[error("{0}")]
    Evaluation(String),
    /// A symbol names nothing, or the revset is empty where one commit is needed.
    #[error("revision {0} not found")]
    NotFound(String),
    /// A commit or change ID prefix matches more than one commit or change.
    #[error("ID prefix {0} is ambiguous")]
    Ambiguous(String),
    /// A change ID names more than one visible commit.
    #[error("change {symbol} is divergent")]
    Divergent {
        symbol: String,
        commits: Vec<CommitId>,
    },
    /// A bookmark or tag has a conflicted target.
    #[error("{kind} {name} is conflicted")]
    ConflictedRef {
        kind: &'static str,
        name: String,
        targets: Vec<CommitId>,
    },
    /// The revset yields more than one commit where one is needed.
    #[error("revset {0} resolves to more than one commit")]
    TooMany(String),
    /// The query ran longer than [`Limits::revset_timeout`](crate::server::project::Limits).
    #[error("the revset query timed out")]
    Timeout,
    #[error(transparent)]
    Internal(#[from] ApiError),
}

impl From<RevsetResolutionError> for ResolveError {
    fn from(err: RevsetResolutionError) -> Self {
        match err {
            RevsetResolutionError::NoSuchRevision { name, .. } => Self::NotFound(name),
            RevsetResolutionError::EmptyString => Self::NotFound(String::new()),
            RevsetResolutionError::WorkspaceMissingWorkingCopy { name } => {
                Self::NotFound(format!("{}@", name.as_symbol()))
            }
            RevsetResolutionError::AmbiguousCommitIdPrefix(prefix)
            | RevsetResolutionError::AmbiguousChangeIdPrefix(prefix) => Self::Ambiguous(prefix),
            RevsetResolutionError::DivergentChangeId {
                symbol,
                visible_targets,
            } => Self::Divergent {
                symbol,
                commits: visible_targets.into_iter().map(|(_, id)| id).collect(),
            },
            RevsetResolutionError::ConflictedRef {
                kind,
                symbol,
                targets,
            } => Self::ConflictedRef {
                kind,
                name: symbol,
                targets,
            },
            err @ (RevsetResolutionError::Backend(_) | RevsetResolutionError::Other(_)) => {
                Self::Internal(jj_err(err))
            }
        }
    }
}

impl From<RevsetEvaluationError> for ResolveError {
    fn from(err: RevsetEvaluationError) -> Self {
        match err {
            // jj reports revsets it cannot evaluate this way; backend failures come as `Backend`.
            RevsetEvaluationError::Other(err) => Self::Evaluation(error_chain(err.as_ref())),
            RevsetEvaluationError::Backend(err) => Self::Internal(backend_err(err)),
        }
    }
}

impl From<JobError> for ResolveError {
    fn from(err: JobError) -> Self {
        match err {
            JobError::TimedOut => Self::Timeout,
            err @ (JobError::Failed(_) | JobError::Read(_)) => Self::Internal(err.into()),
        }
    }
}

impl From<Cancelled> for ResolveError {
    fn from(_: Cancelled) -> Self {
        Self::Timeout
    }
}

impl From<ResolveError> for ApiError {
    fn from(err: ResolveError) -> Self {
        let message = err.to_string();
        match err {
            ResolveError::Parse(_) | ResolveError::Evaluation(_) => {
                ApiError::bad_request("bad_revset", message)
            }
            ResolveError::NotFound(_) => ApiError::not_found("revision_not_found", message),
            ResolveError::Ambiguous(_) => ApiError::bad_request("ambiguous_revision", message),
            ResolveError::Divergent { .. } => ApiError::conflict("divergent_change", message),
            ResolveError::ConflictedRef { .. } => ApiError::conflict("conflicted_ref", message),
            ResolveError::TooMany(_) => ApiError::bad_request("too_many_revisions", message),
            ResolveError::Timeout => JobError::TimedOut.into(),
            ResolveError::Internal(err) => err,
        }
    }
}

impl From<RevsetEvaluationError> for ApiError {
    fn from(err: RevsetEvaluationError) -> Self {
        ResolveError::from(err).into()
    }
}

/// A bookmark or tag; a conflicted target is kept as a merge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedRef {
    pub name: String,
    pub target: RefTarget,
}

impl NamedRef {
    pub fn is_conflicted(&self) -> bool {
        self.target.has_conflict()
    }
}

/// The bookmarks and tags of a snapshot, sorted by name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refs {
    pub bookmarks: Vec<NamedRef>,
    pub tags: Vec<NamedRef>,
}

/// One page of a revset, in jj's order (children before parents).
#[derive(Clone, Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// The revset has more commits after the page.
    pub more: bool,
}

/// How long [`Snapshot::last_change`] looks.
const LAST_CHANGE_TIMEOUT: Duration = Duration::from_secs(1);

/// Most commits of a log's revset that [`Snapshot::log`] counts.
pub const MAX_LOG_COUNT: usize = 10_000;

/// A page of a log ([`Snapshot::log`]) and the size of its revset.
#[derive(Clone, Debug)]
pub struct LogRead {
    pub page: Page<CommitInfo>,
    /// The commits of the revset, skipped and paged ones included; `None` when counting them
    /// would go past [`MAX_LOG_COUNT`] or a quarter of the revset timeout, in the same traversal
    /// that reads the page. Never an estimate.
    pub count: Option<usize>,
}

/// A commit with the shortest unique prefixes of its IDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitInfo {
    pub id: CommitId,
    pub change_id: ChangeId,
    /// Hex digits of the commit ID that identify it.
    pub commit_prefix_len: usize,
    /// Reverse-hex digits of the change ID that identify it.
    pub change_prefix_len: usize,
    pub parents: Vec<CommitId>,
    pub description: String,
    pub author: Signature,
    pub committer: Signature,
    /// The root tree is a conflict.
    pub conflicted: bool,
    /// The change has more than one visible commit.
    pub divergent: bool,
    /// The raw commit carries a signature (not verified).
    pub signed: bool,
}

/// Reads of a project at one operation.
pub struct Snapshot {
    pub(super) project: Arc<Project>,
    pub(super) repo: Arc<JjRepo>,
}

impl Registry {
    /// A snapshot of the project at `path`, at its current operation.
    pub async fn snapshot(&self, path: &ProjectPath) -> ApiResult<Snapshot> {
        let project = self.get(path).await?;
        project.refresh().await?;
        let op = project.current_op();
        Snapshot::at(project, &op).await
    }

    /// A snapshot of the project `id`, at its current operation, wherever it is, also while it
    /// moves. `project_not_found` once it is deleted.
    pub async fn snapshot_by_id(&self, id: ProjectId) -> ApiResult<Snapshot> {
        loop {
            let path = self.storage().path(id).await?;
            match self.snapshot(&path).await {
                Ok(snapshot) if snapshot.project.id == id => return Ok(snapshot),
                result => {
                    // Not there any more, or already moved on: the new path is in storage.
                    if self.storage().path(id).await? == path {
                        return result;
                    }
                }
            }
        }
    }

    /// A snapshot of the project at `path` at the operation `seq`; one whose commits were
    /// pruned is `operation_not_found`.
    #[cfg(test)]
    pub async fn snapshot_at(&self, path: &ProjectPath, seq: u64) -> ApiResult<Snapshot> {
        let project = self.get(path).await?;
        project.refresh().await?;
        let current = project.current_op();
        let op = if seq == current.seq {
            current
        } else {
            Arc::new(project.read_op(seq).await?.ok_or_else(|| {
                ApiError::not_found(
                    "operation_not_found",
                    format!("project {path} has no operation {seq}"),
                )
            })?)
        };
        Snapshot::at(project, &op).await
    }
}

impl Snapshot {
    async fn at(project: Arc<Project>, op: &pb::StoredOperation) -> ApiResult<Self> {
        let view = op.view.clone().unwrap_or_default();
        let repo = jj_repo::repo_at(&project, op.seq, &view).await?;
        Ok(Self { project, repo })
    }

    pub fn op_seq(&self) -> u64 {
        self.repo.op_seq
    }

    /// The name of the default bookmark.
    pub fn trunk(&self) -> &str {
        &self.repo.trunk
    }

    /// The project, for jobs outside this module that run on [`Snapshot::repo`] under the
    /// project's limits.
    pub fn project(&self) -> &Arc<Project> {
        &self.project
    }

    /// The jj repository, for code that needs jj directly. Use it through
    /// [`Snapshot::with_repo`]: jj's store waits for the backend on the calling thread.
    pub fn repo(&self) -> &Arc<ReadonlyRepo> {
        &self.repo.repo
    }

    /// Runs `body` on the repository as a job without a deadline: on a blocking thread, with a
    /// scratch session for the objects jj writes.
    pub async fn with_repo<T: Send + 'static>(
        &self,
        body: impl FnOnce(&Arc<ReadonlyRepo>) -> T + Send + 'static,
    ) -> ApiResult<T> {
        let repo = self.repo.repo.clone();
        job::run(&self.project, None, move || Ok(body(&repo))).await
    }

    /// Runs the future of `body` on the repository as a job under `timeout`, on a blocking
    /// thread that waits for it.
    pub(super) async fn job<T, F, Fut>(&self, timeout: Duration, body: F) -> ApiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(Arc<ReadonlyRepo>) -> Fut + Send + 'static,
        Fut: Future<Output = ApiResult<T>>,
    {
        let repo = self.repo.repo.clone();
        job::run(&self.project, Some(timeout), move || {
            futures::executor::block_on(body(repo))
        })
        .await
    }

    pub fn refs(&self) -> Refs {
        let view = self.repo.repo.view();
        let named = |(name, target): (&jj_lib::ref_name::RefName, &RefTarget)| NamedRef {
            name: name.as_str().to_owned(),
            target: target.clone(),
        };
        Refs {
            bookmarks: view.local_bookmarks().map(named).collect(),
            tags: view.local_tags().map(named).collect(),
        }
    }

    fn timeout(&self) -> Duration {
        self.project.limits().revset_timeout
    }

    /// The one commit of the revset `rev`.
    pub async fn resolve(&self, rev: &str) -> Result<CommitId, ResolveError> {
        let repo = self.repo.clone();
        let rev = rev.to_owned();
        job::run(&self.project, Some(self.timeout()), move || {
            let revset = parse(&repo, &rev)?.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                let mut stream = revset.stream();
                let mut found = None;
                while let Some(id) = stream.next().await {
                    job::check()?;
                    if found.replace(id?).is_some() {
                        return Err(ResolveError::TooMany(rev));
                    }
                }
                found.ok_or(ResolveError::NotFound(rev))
            })
        })
        .await
    }

    /// The `limit` commits of `revset` after the first `offset`, in jj's order. `limit` is at
    /// most [`Limits::revset_page_rows`]. Skipped commits count against the deadline but are not
    /// read.
    ///
    /// [`Limits::revset_page_rows`]: crate::server::project::Limits::revset_page_rows
    pub async fn evaluate(
        &self,
        revset: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Page<CommitInfo>, ResolveError> {
        Ok(self.read_log(revset, None, offset, limit, None).await?.page)
    }

    /// A page of `revset` as [`Snapshot::evaluate`] reads it, with the size of the revset when
    /// it is cheap to count ([`LogRead::count`]). With a `file`, the revset is narrowed to the
    /// commits that change that path or a path below it, as `jj log -r REVSET PATH` does; the
    /// filter is built from the repository path itself, so it needs no workspace (see the
    /// module documentation of [`crate::server::reads`]). The root path narrows nothing. A merge
    /// too complex for that ([`merges`]) is listed when it differs from each of its parents.
    pub async fn log(
        &self,
        revset: &str,
        file: Option<&RepoPath>,
        offset: usize,
        limit: usize,
    ) -> Result<LogRead, ResolveError> {
        self.read_log(revset, file, offset, limit, Some(self.timeout() / 4))
            .await
    }

    /// One traversal of the revset for both: the page, then, with a `count_budget`, the rest of
    /// the revset's commit IDs (no commit is read) up to [`MAX_LOG_COUNT`] or that long,
    /// whichever comes first.
    async fn read_log(
        &self,
        revset: &str,
        file: Option<&RepoPath>,
        offset: usize,
        limit: usize,
        count_budget: Option<Duration>,
    ) -> Result<LogRead, ResolveError> {
        let limit = limit.min(self.project.limits().revset_page_rows);
        let project = self.project.clone();
        let repo = self.repo.clone();
        let revset = revset.to_owned();
        let file = file.map(RepoPath::to_owned);
        job::run(&self.project, Some(self.timeout()), move || {
            let started = Instant::now();
            let mut expression = parse(&repo, &revset)?;
            if let Some(file) = file {
                let files = FilesetExpression::prefix_path(file);
                expression = expression.intersection(&merges::changes(&repo.repo, files));
            }
            let evaluated = expression.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                let mut stream = evaluated.stream();
                let mut seen = 0;
                let mut ids = Vec::new();
                let mut more = false;
                let exhausted = loop {
                    let Some(id) = stream.next().await else {
                        break true;
                    };
                    job::check()?;
                    let id = id?;
                    seen += 1;
                    if seen <= offset {
                        continue;
                    }
                    if ids.len() < limit {
                        ids.push(id);
                        continue;
                    }
                    more = true;
                    if count_budget
                        .is_none_or(|budget| seen > MAX_LOG_COUNT || started.elapsed() >= budget)
                    {
                        break false;
                    }
                };
                drop(stream);
                let raw: Vec<Bytes> = ids
                    .iter()
                    .map(|id| Bytes::copy_from_slice(id.as_bytes()))
                    .collect();
                job::prefetch_signatures(&project, &raw).await?;
                let mut items = Vec::with_capacity(ids.len());
                for id in &ids {
                    items.push(commit_info(&repo, id).await?);
                }
                Ok(LogRead {
                    page: Page { items, more },
                    count: (count_budget.is_some() && exhausted).then_some(seen),
                })
            })
        })
        .await
    }

    /// Counts commits reachable from `commit` (excluding jj's synthetic `root()`), matching
    /// `git rev-list --count`. Returns `Ok(None)` if the history exceeds `max` or times out.
    pub async fn rev_count(
        &self,
        commit: &CommitId,
        max: u64,
    ) -> Result<Option<u64>, ResolveError> {
        let repo = self.repo.clone();
        let revset = format!("::commit_id({}) ~ root()", commit.hex());
        let timeout = self.timeout();
        let result = job::run(&self.project, Some(timeout), move || {
            let evaluated = parse(&repo, &revset)?.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                let mut stream = evaluated.stream();
                let mut count: u64 = 0;
                while let Some(item) = stream.next().await {
                    job::check()?;
                    let _ = item?;
                    count += 1;
                    if count > max {
                        return Ok(None);
                    }
                }
                Ok(Some(count))
            })
        })
        .await;
        match result {
            Err(ResolveError::Timeout) => Ok(None),
            other => other,
        }
    }

    /// Whether `commit` is reachable from `trunk()` or any local tag in this snapshot.
    pub async fn is_in_trunk_or_tag(&self, commit: &CommitId) -> Result<bool, ResolveError> {
        let repo = self.repo.clone();
        let revset = format!("(trunk() | tags()) & commit_id({})::", commit.hex());
        let timeout = self.timeout();
        job::run(&self.project, Some(timeout), move || {
            let evaluated = parse(&repo, &revset)?.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                match evaluated.stream().next().await {
                    Some(item) => {
                        let _ = item?;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            })
        })
        .await
    }

    /// Whether `commit` is reachable from any local bookmark or tag in this snapshot.
    pub async fn is_in_bookmark_or_tag(&self, commit: &CommitId) -> Result<bool, ResolveError> {
        let repo = self.repo.clone();
        let revset = format!("(bookmarks() | tags()) & commit_id({})::", commit.hex());
        let timeout = self.timeout();
        job::run(&self.project, Some(timeout), move || {
            let evaluated = parse(&repo, &revset)?.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                match evaluated.stream().next().await {
                    Some(item) => {
                        let _ = item?;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            })
        })
        .await
    }

    /// The newest commit in the history of `commit` that changed `file`, or a path below it;
    /// `None` also when it isn't found within [`LAST_CHANGE_TIMEOUT`].
    pub async fn last_change(
        &self,
        commit: &CommitId,
        file: &RepoPath,
    ) -> Result<Option<CommitInfo>, ResolveError> {
        let repo = self.repo.clone();
        let revset = format!("::commit_id({})", commit.hex());
        let file = file.to_owned();
        let timeout = self.timeout().min(LAST_CHANGE_TIMEOUT);
        let found = job::run(&self.project, Some(timeout), move || {
            let files = FilesetExpression::prefix_path(file);
            let expression =
                parse(&repo, &revset)?.intersection(&merges::changes(&repo.repo, files));
            let evaluated = expression.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                match evaluated.stream().next().await {
                    Some(id) => Ok(Some(commit_info(&repo, &id?).await?)),
                    None => Ok(None),
                }
            })
        });
        match found.await {
            Err(ResolveError::Timeout) => Ok(None),
            Err(ResolveError::Internal(err)) if err.code == MERGES_BUSY => Ok(None),
            found => found,
        }
    }

    /// The number of commits of `revset`, counting no further than `max`: `(max, true)` when it
    /// has more. No commit is read.
    pub async fn count(&self, revset: &str, max: usize) -> Result<(usize, bool), ResolveError> {
        let repo = self.repo.clone();
        let revset = revset.to_owned();
        job::run(&self.project, Some(self.timeout()), move || {
            let evaluated = parse(&repo, &revset)?.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                let mut stream = evaluated.stream();
                let mut count = 0;
                while let Some(id) = stream.next().await {
                    job::check()?;
                    id?;
                    if count == max {
                        return Ok((max, true));
                    }
                    count += 1;
                }
                Ok((count, false))
            })
        })
        .await
    }

    /// A commit, visible or not, with its shortest unique prefixes. An unknown commit is
    /// `object_not_found`.
    pub async fn commit(&self, id: &CommitId) -> ApiResult<CommitInfo> {
        let repo = self.repo.clone();
        let id = id.clone();
        job::run(&self.project, None, move || {
            futures::executor::block_on(commit_info(&repo, &id))
        })
        .await
    }
}

/// Longest revset text that a query parses.
const MAX_REVSET_LEN: usize = 16 << 10;

/// Deepest nesting of a revset that a query parses, as [`measure`] counts it. jj parses,
/// resolves, optimizes and evaluates a revset recursively, so a deeper one could overflow the
/// stack of a job's thread and abort the process.
const MAX_REVSET_DEPTH: usize = 100;

/// Most parsing work of a revset that a query accepts, as [`measure`] estimates it. jj's
/// grammar parses a group in parentheses (or a function's arguments) about three times per
/// level around it, since `range_expression` tries its alternatives one after another, each
/// from the start; the work grows exponentially with the nesting, and a parse cannot be
/// interrupted. This allows a revset of 16 KiB two levels deep, or one nested nine levels.
const MAX_REVSET_COST: u64 = 250_000;

/// Deepest nesting of `{…}` in a glob, and of groups in a regex, that a query compiles. globset
/// stores, clones and drops nested alternates recursively, and jj panics at a glob whose regex nests
/// deeper than the regex crate allows (250).
const MAX_PATTERN_DEPTH: usize = 50;

/// Most memory of one compiled regex of a query, in bytes. A counted repetition of a few characters
/// can take any amount.
const MAX_REGEX_BYTES: usize = 2 << 20;

/// Most regexes of one query.
const MAX_REGEXES: usize = 8;

/// Whether what `text` yields can change with the time: whether it asks for a date, which can be
/// relative (`author_date(after:"1 day ago")`). `true` for any text with the name of a function that
/// does.
pub(crate) fn depends_on_time(text: &str) -> bool {
    text.contains("_date(")
}

/// Parses `text` and resolves its symbols in `repo`. A revset longer than [`MAX_REVSET_LEN`],
/// deeper than [`MAX_REVSET_DEPTH`], or costlier to parse than [`MAX_REVSET_COST`] is refused
/// before jj sees it, and one with a pattern or function that the server doesn't allow
/// ([`check_syntax`]) before jj compiles anything. The filters of the result merge no more than the
/// server allows ([`merges::guard`]).
pub(super) fn parse(
    repo: &JjRepo,
    text: &str,
) -> Result<Arc<ResolvedRevsetExpression>, ResolveError> {
    if text.len() > MAX_REVSET_LEN {
        return Err(ResolveError::Parse(format!(
            "the revset is longer than {MAX_REVSET_LEN} bytes"
        )));
    }
    let size = measure(text);
    if size.depth > MAX_REVSET_DEPTH {
        return Err(ResolveError::Parse(format!(
            "the revset nests deeper than {MAX_REVSET_DEPTH} levels"
        )));
    }
    if size.cost > MAX_REVSET_COST {
        return Err(ResolveError::Parse(
            "the revset nests too many parentheses for its length".to_owned(),
        ));
    }
    // Only a quoted string can hold more than a name with `*`.
    if text.contains(['"', '\'']) || text.contains("at_operation") {
        let syntax =
            revset::parse_program(text).map_err(|err| ResolveError::Parse(error_chain(&err)))?;
        check_syntax(&syntax).map_err(ResolveError::Parse)?;
    }
    if is_commit_id_name(text)
        && let Some(id) = CommitId::try_from_hex(text)
    {
        return if repo.repo.index().has_id(&id).map_err(jj_err)? {
            Ok(ResolvedRevsetExpression::commit(id))
        } else {
            Err(ResolveError::NotFound(text.to_owned()))
        };
    }
    let context = &repo.revsets;
    let fileset_aliases = FilesetAliasesMap::new();
    let parse_context = RevsetParseContext {
        aliases_map: &context.aliases,
        local_variables: HashMap::new(),
        user_email: USER_EMAIL,
        date_pattern_context: chrono::Utc::now().fixed_offset().into(),
        default_ignored_remote: None,
        fileset_aliases_map: &fileset_aliases,
        extensions: &context.extensions,
        workspace: None,
    };
    let mut diagnostics = RevsetDiagnostics::new();
    let expression = revset::parse(&mut diagnostics, text, &parse_context)
        .map_err(|err| ResolveError::Parse(error_chain(&err)))?;
    let resolver = SymbolResolver::new(repo.repo.as_ref(), context.extensions.symbol_resolvers())
        .with_id_prefix_context(&context.id_prefix);
    let expression = expression.resolve_user_expression(repo.repo.as_ref(), &resolver)?;
    Ok(merges::guard(&repo.repo, &expression))
}

/// Refuses, with a message, a revset that reads another operation than the current one, or that has
/// a pattern too deep or too large to compile. jj expands neither aliases nor patterns from `syntax`.
fn check_syntax(syntax: &ExpressionNode) -> Result<(), String> {
    let mut regexes = 0;
    let mut nodes = vec![syntax];
    while let Some(node) = nodes.pop() {
        match &node.kind {
            // jj reads a string without a kind as a glob where it takes a pattern.
            ExpressionKind::String(text) => check_glob(text)?,
            ExpressionKind::Pattern(pattern) => match (pattern.name, &pattern.value.kind) {
                ("regex" | "regex-i", ExpressionKind::String(text)) => {
                    regexes += 1;
                    if regexes > MAX_REGEXES {
                        return Err(format!("it has more than {MAX_REGEXES} regexes"));
                    }
                    regex::bytes::RegexBuilder::new(text)
                        .case_insensitive(pattern.name == "regex-i")
                        .nest_limit(MAX_PATTERN_DEPTH as u32)
                        .size_limit(MAX_REGEX_BYTES)
                        .build()
                        .map_err(|err| err.to_string())?;
                }
                ("glob" | "glob-i", ExpressionKind::String(text)) => check_glob(text)?,
                // jj takes only a string or a name here.
                _ => {}
            },
            ExpressionKind::Unary(_, of) | ExpressionKind::AliasExpanded(_, of) => nodes.push(of),
            ExpressionKind::Binary(_, a, b) => nodes.extend([&**a, &**b]),
            ExpressionKind::UnionAll(terms) => nodes.extend(terms),
            ExpressionKind::FunctionCall(call) => {
                if call.name == "at_operation" {
                    return Err("at_operation() is not available on the server".to_owned());
                }
                nodes.extend(&call.args);
                nodes.extend(call.keyword_args.iter().map(|arg| &arg.value));
            }
            ExpressionKind::Identifier(_)
            | ExpressionKind::RemoteSymbol(_)
            | ExpressionKind::AtWorkspace(_)
            | ExpressionKind::AtCurrentWorkspace
            | ExpressionKind::DagRangeAll
            | ExpressionKind::RangeAll => {}
        }
    }
    Ok(())
}

/// Refuses the glob `text` if its `{…}` nest too deep. This reads escapes and classes as globset
/// does, so that a brace which globset takes literally closes nothing.
fn check_glob(text: &str) -> Result<(), String> {
    let mut depth = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\\' => {
                chars.next();
            }
            '[' => {
                chars.next_if(|char| matches!(char, '!' | '^'));
                // A `]` at the start is a member of the class.
                chars.next();
                chars.by_ref().find(|&char| char == ']');
            }
            '{' => {
                depth += 1;
                if depth > MAX_PATTERN_DEPTH {
                    return Err(format!(
                        "a glob nests braces deeper than {MAX_PATTERN_DEPTH} levels"
                    ));
                }
            }
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    Ok(())
}

/// What [`measure`] tells of a revset.
#[derive(Debug, PartialEq, Eq)]
struct RevsetSize {
    /// An upper bound of the depth of its syntax tree.
    depth: usize,
    /// An estimate of the work of parsing it: each byte weighs 3 to the power of the number of
    /// parentheses around it.
    cost: u64,
}

/// Measures the revset `text` (and a fileset expression in it, which jj reparses from the same
/// text) without parsing it. The depth bound is, per parenthesis level, the most operators of
/// one union term or argument plus the deepest group in it, plus the depth of the balanced tree
/// jj makes of its union terms. Quoted strings hold no operators or groups; a `-`, `+` or `.`
/// inside a name like `feature-x` or `v1.2` is not an operator.
fn measure(text: &str) -> RevsetSize {
    #[derive(Default)]
    struct Level {
        /// Operators of the current term.
        ops: usize,
        /// The deepest group of the current term.
        inner: usize,
        /// The deepest term so far.
        deepest: usize,
        terms: usize,
    }

    impl Level {
        fn end_term(&mut self) {
            self.deepest = self.deepest.max(self.ops + self.inner);
            (self.ops, self.inner) = (0, 0);
            self.terms += 1;
        }

        fn depth(mut self) -> usize {
            self.end_term();
            self.deepest + self.terms.next_power_of_two().trailing_zeros() as usize
        }
    }

    fn top(levels: &mut [Level]) -> &mut Level {
        levels.last_mut().expect("the outermost level stays")
    }

    let is_name = |byte: u8| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'*' | b'/') || byte >= 0x80
    };
    let bytes = text.as_bytes();
    let mut levels = vec![Level::default()];
    let mut cost = 0u64;
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        // The weight of the bytes at the current level; a group's parentheses weigh as the
        // level around it.
        let weight = 3u64.saturating_pow(u32::try_from(levels.len() - 1).unwrap_or(u32::MAX));
        match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
            }
            b'\'' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'\'' {
                    at += 1;
                }
            }
            b'(' => {
                levels.push(Level::default());
                if levels.len() > MAX_REVSET_DEPTH {
                    return RevsetSize {
                        depth: levels.len(),
                        cost: u64::MAX,
                    };
                }
            }
            b')' if levels.len() > 1 => {
                let depth = levels.pop().expect("an inner level").depth() + 1;
                let outer = top(&mut levels);
                outer.inner = outer.inner.max(depth);
            }
            b'|' | b',' => top(&mut levels).end_term(),
            separator @ (b'-' | b'+' | b'.') => {
                let end = if separator == b'-' {
                    at + bytes[at..].iter().take_while(|&&byte| byte == b'-').count()
                } else {
                    at + 1
                };
                let in_name = at > 0
                    && is_name(bytes[at - 1])
                    && bytes.get(end).copied().is_some_and(is_name);
                if !in_name {
                    top(&mut levels).ops += end - at;
                }
                at = end - 1;
            }
            b'&' | b'~' | b':' | b'^' | b'@' | b'=' => top(&mut levels).ops += 1,
            _ => {}
        }
        let weight = match bytes[start] {
            b')' => weight / 3,
            _ => weight,
        };
        let scanned = (at.min(bytes.len() - 1) + 1 - start) as u64;
        cost = cost.saturating_add(weight.saturating_mul(scanned));
        at += 1;
    }
    let mut depth = 0;
    while let Some(level) = levels.pop() {
        depth += level.depth() + 1;
    }
    RevsetSize { depth, cost }
}

async fn commit_info(repo: &JjRepo, id: &CommitId) -> ApiResult<CommitInfo> {
    let jj = repo.repo.as_ref();
    let commit = jj.store().get_commit_async(id).await.map_err(backend_err)?;
    let prefixes = repo.revsets.id_prefix.populate(jj).map_err(jj_err)?;
    let commit_prefix_len = prefixes
        .shortest_commit_prefix_len(jj, id)
        .map_err(jj_err)?;
    let change_prefix_len = prefixes
        .shortest_change_prefix_len(jj, commit.change_id())
        .map_err(jj_err)?;
    let divergent = jj
        .resolve_change_id(commit.change_id())
        .map_err(jj_err)?
        .is_some_and(|targets| targets.is_divergent());
    Ok(CommitInfo {
        id: id.clone(),
        change_id: commit.change_id().clone(),
        commit_prefix_len,
        change_prefix_len,
        parents: commit.parent_ids().to_vec(),
        description: commit.description().to_owned(),
        author: commit.author().clone(),
        committer: commit.committer().clone(),
        conflicted: commit.has_conflict(),
        divergent,
        signed: commit.is_signed(),
    })
}

#[cfg(test)]
mod tests {
    use super::MAX_REVSET_COST;
    use super::measure;

    fn depth(text: &str) -> usize {
        measure(text).depth
    }

    #[test]
    fn revset_depth_bounds_nesting_but_not_names_strings_or_unions() {
        assert_eq!(depth("main"), 1);
        assert_eq!(depth("feature-x | v1.2.3 | a--b | c+d"), 3);
        assert_eq!(depth("description(\"((((((~~~~\")"), 2);
        assert_eq!(depth("'))))'"), 1);
        assert!(depth("main---") >= 4);
        assert!(depth("::main..") >= 5);
        assert!(depth(&format!("{}x{}", "(".repeat(50), ")".repeat(50))) >= 51);
        assert!(depth(&"~".repeat(500)) >= 500);
        assert!(depth(&format!("x{}", "-".repeat(500))) >= 500);
        // Unclosed groups count too.
        assert!(depth(&"(".repeat(10_000)) > 100);
        // 1024 union terms are a balanced tree of depth 10.
        let union = vec!["x"; 1024].join("|");
        assert_eq!(depth(&union), 11);
    }

    #[test]
    fn revset_cost_grows_threefold_per_parenthesis_level() {
        assert_eq!(measure("main").cost, 4);
        // `f(` and `)` weigh as the outer level, `x` three times as much.
        assert_eq!(measure("f(x)").cost, 1 + 1 + 3 + 1);
        assert_eq!(measure("f(\"((((\")").cost, 2 + 6 * 3 + 1);
        let nested =
            |levels: usize| format!("{}main{}", "heads(".repeat(levels), ")".repeat(levels));
        assert!(measure(&nested(9)).cost <= MAX_REVSET_COST);
        assert!(measure(&nested(10)).cost > MAX_REVSET_COST);
        // A long union two levels deep passes; deeper, it is refused.
        let union = vec!["main"; 3000].join("|");
        assert!(measure(&format!("heads(::({union}))")).cost <= MAX_REVSET_COST);
        assert!(measure(&format!("heads(::(({union})))")).cost > MAX_REVSET_COST);
    }
}
