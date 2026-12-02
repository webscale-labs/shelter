//! Reads of hosted projects for the web UI (Treat RPCs) and the JSON REST API
//! ([`crate::server::rest`]): refs, revisions, commit logs, and commits, with jj's semantics
//! through [`Snapshot`].
//!
//! Every call reads the project's current operation and reports its `op_seq`, so a client that
//! pages through a log can tell when the project changed between pages. Commit IDs are lower-case
//! hex; change IDs are jj's reverse hex. Each comes with the length of its shortest unique prefix.
//!
//! Access: every signed-in user (RPCs, [`SignedIn`]) and every API caller (REST, cookie session
//! or bearer token) may read every project, as projects have no visibility setting yet.

use chrono::DateTime;
use chrono::Utc;
use jj_lib::backend;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::snapshot::CommitInfo;
use crate::server::repo::snapshot::NamedRef;
use crate::server::storage::ProjectPath;

/// The revset of a log that names none: every visible commit, in jj's order.
pub const DEFAULT_LOG_REVSET: &str = "all()";

/// Rows of a log page that names no limit.
pub const DEFAULT_LOG_LIMIT: usize = 50;

/// An author or committer.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub email: String,
    pub timestamp: DateTime<Utc>,
    /// Offset from UTC in minutes at the time of the signature.
    pub tz_offset_minutes: i64,
}

impl From<&backend::Signature> for Person {
    fn from(signature: &backend::Signature) -> Self {
        Self {
            name: signature.name.clone(),
            email: signature.email.clone(),
            timestamp: DateTime::from_timestamp_millis(signature.timestamp.timestamp.0)
                .unwrap_or_default(),
            tz_offset_minutes: i64::from(signature.timestamp.tz_offset),
        }
    }
}

/// A commit with the shortest unique prefixes of its IDs.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitSummary {
    pub commit_id: String,
    /// Hex digits of `commit_id` that identify the commit.
    pub commit_prefix_len: i64,
    pub change_id: String,
    /// Reverse-hex digits of `change_id` that identify the change.
    pub change_prefix_len: i64,
    pub parents: Vec<String>,
    pub description: String,
    pub author: Person,
    pub committer: Person,
    /// The commit's tree is a jj conflict.
    pub conflicted: bool,
    /// The change has more than one visible commit.
    pub divergent: bool,
    /// The commit carries a cryptographic signature (not verified).
    pub signed: bool,
}

impl From<&CommitInfo> for CommitSummary {
    fn from(info: &CommitInfo) -> Self {
        Self {
            commit_id: info.id.hex(),
            commit_prefix_len: i64::try_from(info.commit_prefix_len).unwrap_or(i64::MAX),
            change_id: info.change_id.reverse_hex(),
            change_prefix_len: i64::try_from(info.change_prefix_len).unwrap_or(i64::MAX),
            parents: info.parents.iter().map(|parent| parent.hex()).collect(),
            description: info.description.clone(),
            author: Person::from(&info.author),
            committer: Person::from(&info.committer),
            conflicted: info.conflicted,
            divergent: info.divergent,
            signed: info.signed,
        }
    }
}

/// A bookmark or tag. A normal ref has one added commit and no removed ones; a conflicted ref
/// keeps jj's terms, where an absent term is `None` (the ref was absent on that side).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefSummary {
    pub name: String,
    pub conflicted: bool,
    pub adds: Vec<Option<String>>,
    pub removes: Vec<Option<String>>,
}

impl From<&NamedRef> for RefSummary {
    fn from(named: &NamedRef) -> Self {
        let hex = |id: &Option<CommitId>| id.as_ref().map(CommitId::hex);
        let merge = named.target.as_merge();
        Self {
            name: named.name.clone(),
            conflicted: named.is_conflicted(),
            adds: merge.adds().map(hex).collect(),
            removes: merge.removes().map(hex).collect(),
        }
    }
}

/// The bookmarks and tags of a project, sorted by name.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRefs {
    pub op_seq: i64,
    pub bookmarks: Vec<RefSummary>,
    pub tags: Vec<RefSummary>,
}

/// One commit of a project.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitView {
    pub op_seq: i64,
    pub commit: CommitSummary,
}

/// One page of a log, in jj's order (children before parents).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogPage {
    pub op_seq: i64,
    pub revset: String,
    /// Commits of the revset skipped before this page.
    pub offset: i64,
    pub commits: Vec<CommitSummary>,
    /// The revset has more commits after this page.
    pub more: bool,
}

fn op_seq(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

/// Parses a project path from a client.
pub fn project_path(path: &str) -> ApiResult<ProjectPath> {
    ProjectPath::parse(path).ok_or_else(|| {
        ApiError::bad_request("bad_project_path", format!("invalid project path {path:?}"))
    })
}

/// The bookmarks and tags of the project at `path`.
pub async fn refs(state: &AppState, path: &ProjectPath) -> ApiResult<ProjectRefs> {
    let snapshot = state.registry.snapshot(path, None).await?;
    let refs = snapshot.refs();
    Ok(ProjectRefs {
        op_seq: op_seq(snapshot.op_seq()),
        bookmarks: refs.bookmarks.iter().map(RefSummary::from).collect(),
        tags: refs.tags.iter().map(RefSummary::from).collect(),
    })
}

/// The one commit of the revset `rev`: a bookmark, tag, commit or change ID prefix, or any
/// revset that yields one commit.
pub async fn resolve(state: &AppState, path: &ProjectPath, rev: &str) -> ApiResult<CommitView> {
    let snapshot = state.registry.snapshot(path, None).await?;
    let id = snapshot.resolve(rev).await?;
    let info = snapshot.commit(&id).await?;
    Ok(CommitView {
        op_seq: op_seq(snapshot.op_seq()),
        commit: CommitSummary::from(&info),
    })
}

/// `limit` commits of `revset` (default [`DEFAULT_LOG_REVSET`]) after the first `offset`.
pub async fn log(
    state: &AppState,
    path: &ProjectPath,
    revset: Option<&str>,
    offset: usize,
    limit: Option<usize>,
) -> ApiResult<LogPage> {
    let revset = revset
        .filter(|revset| !revset.trim().is_empty())
        .unwrap_or(DEFAULT_LOG_REVSET);
    let limit = limit.unwrap_or(DEFAULT_LOG_LIMIT);
    if limit == 0 {
        return Err(ApiError::bad_request(
            "bad_limit",
            "limit must be at least 1",
        ));
    }
    let snapshot = state.registry.snapshot(path, None).await?;
    let page = snapshot.evaluate(revset, offset, limit).await?;
    Ok(LogPage {
        op_seq: op_seq(snapshot.op_seq()),
        revset: revset.to_owned(),
        offset: i64::try_from(offset).unwrap_or(i64::MAX),
        commits: page.items.iter().map(CommitSummary::from).collect(),
        more: page.more,
    })
}

/// The commit with the full hex ID `commit_id`, visible or hidden.
pub async fn commit(
    state: &AppState,
    path: &ProjectPath,
    commit_id: &str,
) -> ApiResult<CommitView> {
    let snapshot = state.registry.snapshot(path, None).await?;
    let id = full_commit_id(commit_id, snapshot.repo().store().commit_id_length())?;
    let info = snapshot.commit(&id).await?;
    Ok(CommitView {
        op_seq: op_seq(snapshot.op_seq()),
        commit: CommitSummary::from(&info),
    })
}

/// Parses a full commit ID of `len` bytes from lower-case or upper-case hex.
fn full_commit_id(text: &str, len: usize) -> ApiResult<CommitId> {
    let bad = || {
        ApiError::bad_request(
            "bad_commit_id",
            format!("{text:?} is not a full commit ID ({} hex digits)", len * 2),
        )
    };
    let bytes = hex::decode(text).map_err(|_| bad())?;
    if bytes.len() != len {
        return Err(bad());
    }
    Ok(CommitId::new(bytes))
}

/// The error of a read RPC: the message and status of a client error, or an internal failure.
fn rpc_error(err: ApiError) -> treat::Error {
    if err.status.is_server_error() {
        tracing::error!(code = err.code, "{}", err.message);
        treat::Error::internal(err.message)
    } else {
        treat::Error::public(err.message)
            .with_status(treat::FailureStatus::new(err.status.as_u16()))
    }
}

/// The bookmarks and tags of the project at `path`.
#[treat::rpc]
pub async fn project_refs(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
) -> treat::Result<ProjectRefs> {
    async { refs(state, &project_path(&path)?).await }
        .await
        .map_err(rpc_error)
}

/// The one commit that `rev` names in the project at `path`.
#[treat::rpc]
pub async fn resolve_revision(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
) -> treat::Result<CommitView> {
    async { resolve(state, &project_path(&path)?, &rev).await }
        .await
        .map_err(rpc_error)
}

/// One page of the commits of `revset` (default: every visible commit) in the project at
/// `path`, after the first `offset`.
#[treat::rpc]
pub async fn project_log(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    revset: Option<String>,
    offset: Option<i64>,
    limit: Option<i64>,
) -> treat::Result<LogPage> {
    async {
        let offset = count(offset, "offset")?.unwrap_or(0);
        let limit = count(limit, "limit")?;
        log(
            state,
            &project_path(&path)?,
            revset.as_deref(),
            offset,
            limit,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// The commit with the full ID `commit_id` in the project at `path`.
#[treat::rpc]
pub async fn commit_detail(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    commit_id: String,
) -> treat::Result<CommitView> {
    async { commit(state, &project_path(&path)?, &commit_id).await }
        .await
        .map_err(rpc_error)
}

/// A non-negative count parameter.
pub fn count(value: Option<i64>, name: &str) -> ApiResult<Option<usize>> {
    value
        .map(|value| {
            usize::try_from(value).map_err(|_| {
                ApiError::bad_request("bad_parameter", format!("{name} must not be negative"))
            })
        })
        .transpose()
}
