//! Reads of hosted projects for the web UI (Treat RPCs) and the JSON REST API
//! ([`crate::server::rest`]): refs, revisions, commit logs, commits, files, diffs, conflicts, and
//! flakes, with jj's semantics through [`Snapshot`].
//!
//! Every call reads the project's current operation and reports its `op_seq`, so a client that
//! pages through a log can tell when the project changed between pages. Commit IDs are lower-case
//! hex; change IDs are jj's reverse hex. Each comes with the length of its shortest unique prefix.
//!
//! A log narrowed to a path ([`path_log`]) builds jj's `files()` filter from the repository path
//! itself, not from revset text: jj-lib 0.44 parses a fileset argument (`files(...)`,
//! `diff_lines(...)`) only with a workspace's `RepoPathUiConverter`, whose one variant
//! (`Fs { cwd, base }`) maps paths relative to a working directory that the server does not
//! have. A revset that calls such a function stays a `bad_revset`.
//!
//! Access: the RPCs check that the viewer may read the project ([`access::project_path`]). Those that
//! take a [`Visitor`] also answer without an account, within the limits of [`visitors`]. The
//! functions below them take a checked path; the REST API checks it once for all of its reads.

use chrono::DateTime;
use chrono::Utc;
use futures::stream::BoxStream;
use jj_lib::backend;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use shelter_proto::ObjectKind;
use shelter_proto::walk::MAX_PATH_BYTES;
use shelter_proto::walk::MAX_TREE_DEPTH;
use std::sync::Arc;

use crate::AppState;
use crate::server::access;
use crate::server::auth::{SignedIn, Visitor};
use crate::server::cache;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::flake;
use crate::server::flake::FlakeLock;
use crate::server::flake::FlakeNix;
use crate::server::lock_diff::{self, LockFileDiff};
use crate::server::num::saturating_i64;
use crate::server::parse_worker::{Failure, Worker};
use crate::server::project::Caches;
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::conflicts;
use crate::server::repo::conflicts::ConflictFileData;
use crate::server::repo::conflicts::ConflictKind;
use crate::server::repo::conflicts::ConflictSummary;
use crate::server::repo::conflicts::ConflictTerm;
use crate::server::repo::diffs::Change;
use crate::server::repo::diffs::CommitRange;
use crate::server::repo::diffs::TreeDiff;
use crate::server::repo::files;
use crate::server::repo::files::FileData;
use crate::server::repo::files::PathRead;
use crate::server::repo::job;
use crate::server::repo::merges;
use crate::server::repo::snapshot::CommitInfo;
use crate::server::repo::snapshot::NamedRef;
use crate::server::repo::snapshot::Snapshot;
use crate::server::repo::snapshot::depends_on_time;
use crate::server::storage::ProjectPath;
use crate::server::symbols;
use crate::server::tack;
use crate::server::tack::TackView;
use crate::server::typeid::UserId;
use crate::server::visitors;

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
            timestamp: utc(&signature.timestamp),
            tz_offset_minutes: i64::from(signature.timestamp.tz_offset),
        }
    }
}

/// The UTC time of a jj timestamp; one outside chrono's range is the Unix epoch.
pub fn utc(timestamp: &backend::Timestamp) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(timestamp.timestamp.0).unwrap_or_default()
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
            commit_prefix_len: saturating_i64(info.commit_prefix_len),
            change_id: info.change_id.reverse_hex(),
            change_prefix_len: saturating_i64(info.change_prefix_len),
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

/// The bookmarks and tags of a project, sorted by name, and its default bookmark.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectRefs {
    pub op_seq: i64,
    pub bookmarks: Vec<RefSummary>,
    pub tags: Vec<RefSummary>,
    /// The bookmark `trunk()` names, whether or not it exists yet.
    pub default_bookmark: String,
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
    /// Commits of the revset (narrowed to the path of a file log), when it has at most
    /// [`MAX_LOG_COUNT`](crate::server::repo::snapshot::MAX_LOG_COUNT) and counting them, in the
    /// traversal that reads the page, took at most a quarter of the revset timeout; `None`
    /// otherwise. Never an estimate.
    pub count: Option<i64>,
}

pub fn project_path(path: &str) -> ApiResult<ProjectPath> {
    ProjectPath::parse(path).ok_or_else(|| {
        ApiError::bad_request("bad_project_path", format!("invalid project path {path:?}"))
    })
}

/// The memoization of the reads below ([`crate::server::cache::ReadCache`]): each read's result,
/// as its wire JSON, keyed by the read's arguments at the project operation it saw.
///
/// A read runs through this when it can name its key cheaply, which every one below can: a
/// tuple or scalar of its arguments, serialized as JSON. [`Memoized`] holds the project state
/// one read saw, so the same key at another operation is another entry: an answer never crosses
/// a push, a proposal publish, a prune, or a pack rebuild.
///
/// Reads answer their DTO; a failed read answers its error to all who wait for it, and nothing is
/// stored, so the next caller runs it again (an error, such as a timeout, is not deterministic). A
/// diff that is too complex always is, so that is an answer ([`DiffView::too_complex`]). A read
/// whose result depends on more than its arguments and the operation must not run through this:
/// [`flake`] adds the state of the binary cache afterwards. The one exception is a revset with a date,
/// which can be relative to now: nothing is stored for it.
pub(crate) struct Memoized {
    project: Arc<Project>,
    op_seq: u64,
    cache_id: u64,
    caches: Arc<Caches>,
}

impl Memoized {
    /// The state of the reads of `snapshot`.
    pub(crate) fn at(snapshot: &Snapshot) -> Self {
        let project = snapshot.project();
        Self {
            op_seq: snapshot.op_seq(),
            cache_id: project.index_generation(),
            caches: project.caches().clone(),
            project: project.clone(),
        }
    }

    /// The state of the reads of the project at `path`, snapshot once for a request.
    pub(crate) async fn of(state: &AppState, path: &ProjectPath) -> ApiResult<Self> {
        let project = state.registry.get(path).await?;
        project.refresh().await?;
        let op = project.current_op();
        Ok(Self {
            op_seq: op.seq,
            cache_id: project.index_generation(),
            caches: project.caches().clone(),
            project,
        })
    }

    /// The answer of the read `method` with `args`: its memoized result, or `read` run once for
    /// every caller that asks at this operation while it runs. `read` runs on the snapshot of
    /// this request, so a later operation answers through another entry. An error answers those who
    /// wait for it, with nothing stored.
    pub(crate) async fn read<T, A, F, E>(
        &self,
        method: &'static str,
        args: &A,
        read: F,
    ) -> ApiResult<T>
    where
        A: serde::Serialize,
        T: Clone + serde::Serialize + serde::de::DeserializeOwned,
        E: Into<ApiError>,
        F: Future<Output = Result<T, E>>,
    {
        // The read's state lives on the heap, behind one pointer here: every read holds the
        // caller's body inline, and a page asks several, so without this a test thread carries
        // each body's frame through its own and overflows its stack.
        let read = Box::pin(read);
        let args = serde_json::to_string(args).map_err(ApiError::internal)?;
        if depends_on_time(&args) {
            return read.await.map_err(Into::into);
        }
        let key = cache::ReadKey {
            project: self.project.id.clone(),
            method,
            args,
        };
        let lost = |err| ApiError::internal(format!("a memoized read lost its shape: {err}"));
        let answer = self
            .caches
            .reads
            .once(key, self.op_seq, self.cache_id, async {
                serde_json::to_value(&read.await.map_err(Into::into)?).map_err(lost)
            })
            .await?;
        serde_json::from_value(answer).map_err(lost)
    }
}

/// The bookmarks and tags of the project at `path`.
pub async fn refs(state: &AppState, path: &ProjectPath) -> ApiResult<ProjectRefs> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("refs", &(), async {
            let snapshot = state.registry.snapshot(path).await?;
            let refs = snapshot.refs();
            Ok::<_, ApiError>(ProjectRefs {
                op_seq: saturating_i64(snapshot.op_seq()),
                bookmarks: refs.bookmarks.iter().map(RefSummary::from).collect(),
                tags: refs.tags.iter().map(RefSummary::from).collect(),
                default_bookmark: snapshot.trunk().to_owned(),
            })
        })
        .await
}

/// The one commit of the revset `rev`: a bookmark, tag, commit or change ID prefix, or any
/// revset that yields one commit.
pub async fn resolve(state: &AppState, path: &ProjectPath, rev: &str) -> ApiResult<CommitView> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("resolve", &(rev,), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(CommitView {
                op_seq: saturating_i64(snapshot.op_seq()),
                commit: CommitSummary::from(&info),
            })
        })
        .await
}

/// `limit` commits of `revset` (default [`DEFAULT_LOG_REVSET`]) after the first `offset`.
pub async fn log(
    state: &AppState,
    path: &ProjectPath,
    revset: Option<&str>,
    offset: usize,
    limit: Option<usize>,
) -> ApiResult<LogPage> {
    read_log(state, path, revset, None, offset, limit).await
}

/// `limit` commits of `revset` (default [`DEFAULT_LOG_REVSET`]) that change the path
/// `file_path` or a path below it, after the first `offset`: `jj log -r REVSET PATH`.
pub async fn path_log(
    state: &AppState,
    path: &ProjectPath,
    revset: Option<&str>,
    file_path: &str,
    offset: usize,
    limit: Option<usize>,
) -> ApiResult<LogPage> {
    let file = repo_path(file_path)?;
    read_log(state, path, revset, Some(&file), offset, limit).await
}

async fn read_log(
    state: &AppState,
    path: &ProjectPath,
    revset: Option<&str>,
    file: Option<&RepoPath>,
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
    let memoized = Memoized::of(state, path).await?;
    let key = (
        revset,
        file.map(RepoPath::as_internal_file_string),
        offset,
        limit,
    );
    memoized
        .read("log", &key, async {
            let snapshot = state.registry.snapshot(path).await?;
            let read = snapshot.log(revset, file, offset, limit).await?;
            Ok::<_, ApiError>(LogPage {
                op_seq: saturating_i64(snapshot.op_seq()),
                revset: revset.to_owned(),
                offset: saturating_i64(offset),
                commits: read.page.items.iter().map(CommitSummary::from).collect(),
                more: read.page.more,
                count: read.count.map(saturating_i64),
            })
        })
        .await
}

/// The commit with the full hex ID `commit_id`, visible or hidden.
pub async fn commit(
    state: &AppState,
    path: &ProjectPath,
    commit_id: &str,
) -> ApiResult<CommitView> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("commit", &(commit_id,), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = published_commit_id(commit_id, &snapshot)?;
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(CommitView {
                op_seq: saturating_i64(snapshot.op_seq()),
                commit: CommitSummary::from(&info),
            })
        })
        .await
}

/// Parses the full ID of a published commit, visible or hidden. Any other is `object_not_found`,
/// also the commit of a scratch run, which jj reads but only some may see.
pub(crate) fn published_commit_id(text: &str, snapshot: &Snapshot) -> ApiResult<CommitId> {
    let project = snapshot.project();
    let id = full_commit_id(text, project.id_len())?;
    if !project.has_object(ObjectKind::Commit, id.as_bytes()) {
        return Err(commit_not_found(&id));
    }
    Ok(id)
}

/// The error of a commit that doesn't exist, or that the caller may not see.
pub(crate) fn commit_not_found(id: &CommitId) -> ApiError {
    let message = format!("commit {} not found", id.hex());
    ApiError::not_found("object_not_found", message)
}

/// Parses a full commit ID of `len` bytes from lower-case or upper-case hex.
pub(crate) fn full_commit_id(text: &str, len: usize) -> ApiResult<CommitId> {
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

/// The revision of a files view that names none: the project's default bookmark.
pub const DEFAULT_FILES_REV: &str = "trunk()";

/// README names the overview looks for in the root directory, case-insensitively, by priority.
const README_NAMES: [&str; 5] = [
    "readme.md",
    "readme.markdown",
    "readme",
    "readme.txt",
    "readme.rst",
];

/// One entry of a directory.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub kind: files::EntryKind,
    pub executable: bool,
}

/// A path that is not a directory. `text` is its content when that is text (the rule of
/// [`files::text`]: no NUL byte in its first 8000 bytes, UTF-8), at most
/// [`Limits::max_file_text`] bytes of it; a conflicted file's text has jj's conflict markers.
///
/// [`Limits::max_file_text`]: crate::server::project::Limits::max_file_text
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileView {
    pub kind: files::EntryKind,
    pub executable: bool,
    /// Size of the whole content in bytes; of its file terms together for a conflict that is
    /// `too_large`.
    pub size: i64,
    pub binary: bool,
    /// `text` is the first part of the content.
    pub truncated: bool,
    /// A conflict too large to materialize: there is no `text`.
    pub too_large: bool,
    /// A conflict of different kinds of entries (a file and a symlink, a file and a directory),
    /// or of symlinks or submodules: `text` is jj's description of its terms, as
    /// `jj file show` prints it.
    pub kind_conflict: bool,
    pub text: Option<String>,
    pub symlink_target: Option<String>,
    pub submodule_commit: Option<String>,
}

/// A path of a revision: a directory's entries (directories first) or a file.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathView {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit: CommitSummary,
    /// The path, `""` for the root directory.
    pub path: String,
    /// At most [`Limits::max_dir_entries`] entries, those of the first names.
    ///
    /// [`Limits::max_dir_entries`]: crate::server::project::Limits::max_dir_entries
    pub entries: Option<Vec<TreeEntry>>,
    /// The directory has more entries than `entries`.
    pub entries_truncated: bool,
    pub file: Option<FileView>,
}

/// The README of a project's default bookmark.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadmeView {
    pub op_seq: i64,
    pub commit: CommitSummary,
    /// Its name in the root directory.
    pub path: String,
    pub markdown: bool,
    pub text: String,
    pub truncated: bool,
}

/// Largest file that the raw endpoint reads at once. It sends a larger one as it reads it, so that
/// slow clients don't keep the files in memory.
const MAX_RAW_BYTES: usize = 1 << 20;

/// A file's whole content, for the raw endpoint.
pub struct RawFile {
    pub commit_id: CommitId,
    /// The content, or only its start if there is `large`.
    pub bytes: bytes::Bytes,
    /// The size and the content of a file larger than [`MAX_RAW_BYTES`].
    pub large: Option<(u64, BoxStream<'static, ApiResult<bytes::Bytes>>)>,
}

/// A repository path from a client: `/`-separated, `""` for the root. `.` and `..` components
/// are refused: no tree holds them. So is a path beyond the limits of a push: jj makes a nested
/// map of the path to filter a log by, and drops it recursively.
pub(crate) fn repo_path(text: &str) -> ApiResult<RepoPathBuf> {
    let trimmed = text.trim_matches('/');
    if trimmed.len() > MAX_PATH_BYTES as usize
        || trimmed.split('/').count() > MAX_TREE_DEPTH as usize + 1
    {
        return Err(ApiError::bad_request(
            "bad_path",
            format!(
                "the path is longer than {MAX_PATH_BYTES} bytes, or in more than \
                 {MAX_TREE_DEPTH} folders"
            ),
        ));
    }
    let bad = || ApiError::bad_request("bad_path", format!("invalid path {text:?}"));
    if trimmed
        .split('/')
        .any(|component| component == "." || component == "..")
    {
        return Err(bad());
    }
    RepoPathBuf::from_internal_string(trimmed).map_err(|_| bad())
}

fn path_not_found(rev: &str, path: &RepoPath) -> ApiError {
    ApiError::not_found(
        "path_not_found",
        format!("{rev} has no path {:?}", path.as_internal_file_string()),
    )
}

fn is_directory(path: &RepoPath) -> ApiError {
    ApiError::bad_request(
        "is_directory",
        format!("{:?} is a directory", path.as_internal_file_string()),
    )
}

pub(crate) fn file_view(data: FileData) -> FileView {
    let text = match data.kind {
        files::EntryKind::File | files::EntryKind::Conflict | files::EntryKind::Symlink
            if !data.too_large =>
        {
            data.text().map(str::to_owned)
        }
        _ => None,
    };
    let has_content = !data.bytes.is_empty();
    FileView {
        kind: data.kind,
        executable: data.executable,
        size: saturating_i64(data.size),
        binary: has_content && text.is_none(),
        truncated: data.truncated,
        too_large: data.too_large,
        kind_conflict: data.kind_conflict,
        text,
        symlink_target: data.symlink_target,
        submodule_commit: data.submodule.as_ref().map(CommitId::hex),
    }
}

/// The path `file_path` of the revision `rev` (default [`DEFAULT_FILES_REV`]): a directory's
/// entries or a file's content.
pub async fn browse(
    state: &AppState,
    path: &ProjectPath,
    rev: Option<&str>,
    file_path: &str,
) -> ApiResult<PathView> {
    let rev = rev
        .filter(|rev| !rev.trim().is_empty())
        .unwrap_or(DEFAULT_FILES_REV);
    let repo_path = repo_path(file_path)?;
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read(
            "browse",
            &(rev, repo_path.as_internal_file_string()),
            async {
                let snapshot = state.registry.snapshot(path).await?;
                let id = snapshot.resolve(rev).await?;
                let info = snapshot.commit(&id).await?;
                let max_text = state.registry.limits().max_file_text;
                let (entries, entries_truncated, file) =
                    match snapshot.read_path(&id, &repo_path, Some(max_text)).await? {
                        PathRead::Missing => return Err(path_not_found(rev, &repo_path)),
                        PathRead::Directory { entries, truncated } => (
                            Some(
                                entries
                                    .into_iter()
                                    .map(|entry| TreeEntry {
                                        name: entry.name,
                                        kind: entry.kind,
                                        executable: entry.executable,
                                    })
                                    .collect(),
                            ),
                            truncated,
                            None,
                        ),
                        PathRead::File(data) => (None, false, Some(file_view(data))),
                    };
                Ok::<_, ApiError>(PathView {
                    op_seq: saturating_i64(snapshot.op_seq()),
                    rev: rev.to_owned(),
                    commit: CommitSummary::from(&info),
                    path: repo_path.as_internal_file_string().to_owned(),
                    entries,
                    entries_truncated,
                    file,
                })
            },
        )
        .await
}

/// The README in the root directory of the project's default bookmark, if it has a text one.
pub async fn readme(state: &AppState, path: &ProjectPath) -> ApiResult<Option<ReadmeView>> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("readme", &(), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = snapshot.resolve(DEFAULT_FILES_REV).await?;
            let PathRead::Directory { entries, .. } =
                snapshot.read_path(&id, RepoPath::root(), None).await?
            else {
                return Ok(None);
            };
            let found = README_NAMES.iter().find_map(|name| {
                entries.iter().find(|entry| {
                    entry.name.eq_ignore_ascii_case(name)
                        && matches!(
                            entry.kind,
                            files::EntryKind::File | files::EntryKind::Conflict
                        )
                })
            });
            let Some(entry) = found else {
                return Ok(None);
            };
            let file_path = repo_path(&entry.name)?;
            let max_text = state.registry.limits().max_file_text;
            let PathRead::File(data) = snapshot.read_path(&id, &file_path, Some(max_text)).await?
            else {
                return Ok(None);
            };
            if data.too_large || data.kind_conflict {
                return Ok(None);
            }
            let truncated = data.truncated;
            let Some(text) = data.text().map(str::to_owned) else {
                return Ok(None);
            };
            let info = snapshot.commit(&id).await?;
            let lower = entry.name.to_ascii_lowercase();
            Ok::<_, ApiError>(Some(ReadmeView {
                op_seq: saturating_i64(snapshot.op_seq()),
                commit: CommitSummary::from(&info),
                markdown: lower.ends_with(".md") || lower.ends_with(".markdown"),
                path: entry.name.clone(),
                text,
                truncated,
            }))
        })
        .await
}

/// The whole content of the file `file_path` of the revision `rev`. A conflict too large to
/// materialize is `conflict_too_large`.
pub async fn raw(
    state: &AppState,
    path: &ProjectPath,
    rev: &str,
    file_path: &str,
) -> ApiResult<RawFile> {
    let repo_path = repo_path(file_path)?;
    let snapshot = state.registry.snapshot(path).await?;
    let commit_id = snapshot.resolve(rev).await?;
    let mut read = snapshot
        .read_path(&commit_id, &repo_path, Some(MAX_RAW_BYTES))
        .await?;
    let mut large = None;
    if matches!(&read, PathRead::File(data) if data.truncated) {
        let project = snapshot.project();
        let stored = match snapshot.file_id(&commit_id, &repo_path).await? {
            Some(id) => ShelterBackend::stored_blob_kind(project, id.as_bytes())
                .await?
                .map(|kind| (kind, id)),
            None => None,
        };
        match stored {
            Some((kind, id)) => large = Some(project.stream_payload(kind, id.as_bytes()).await?),
            // The text of a conflict, whose size is limited.
            None => read = snapshot.read_path(&commit_id, &repo_path, None).await?,
        }
    }
    match read {
        PathRead::File(data) if data.too_large => Err(ApiError::conflict(
            "conflict_too_large",
            format!("the conflict at {file_path:?} is too large to materialize"),
        )),
        PathRead::File(data) => Ok(RawFile {
            commit_id,
            bytes: data.bytes,
            large,
        }),
        PathRead::Directory { .. } => Err(is_directory(&repo_path)),
        PathRead::Missing => Err(path_not_found(rev, &repo_path)),
    }
}

/// Most bytes of a file that a symbol outline reads; a larger file has none (`too_large`).
pub const MAX_SYMBOLS_FILE: usize = 512 << 10;

/// Most symbols of an outline; the rest are dropped (`truncated`).
pub const MAX_SYMBOLS: usize = 1_000;

/// One declaration of a file.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: symbols::Kind,
    /// 1-based, as the code view numbers lines.
    pub line: i64,
}

/// Why a file has no outline.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoOutline {
    /// No parser for the file's language (see [`crate::server::symbols`]).
    Language,
    /// Its content is not text.
    Binary,
    /// It is larger than [`MAX_SYMBOLS_FILE`].
    TooLarge,
    /// It is conflicted.
    Conflict,
    /// It is a symlink or a submodule.
    NotFile,
    /// It crashes the parser, or needs too much memory there.
    Unparsable,
}

/// The declarations of a file, in file order, extracted from its syntax tree
/// ([`crate::server::symbols`]).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSymbols {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit_id: String,
    pub path: String,
    /// The language whose parser read the file.
    pub language: Option<String>,
    /// At most [`MAX_SYMBOLS`].
    pub symbols: Vec<Symbol>,
    /// The file has more symbols than `symbols`.
    pub truncated: bool,
    /// Why there is no outline; `symbols` is empty then.
    pub unavailable: Option<NoOutline>,
}

/// The declarations of the file `file_path` of the one commit `rev` names. A directory is
/// `is_directory`, an absent path `path_not_found`. `caller` is `None` for a visitor.
pub async fn file_symbols_at(
    state: &AppState,
    path: &ProjectPath,
    rev: &str,
    file_path: &str,
    caller: Option<&UserId>,
) -> ApiResult<FileSymbols> {
    let repo_path = repo_path(file_path)?;
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read(
            "file_symbols",
            &(rev, repo_path.as_internal_file_string()),
            async {
                let snapshot = state.registry.snapshot(path).await?;
                let id = snapshot.resolve(rev).await?;
                let data = match snapshot
                    .read_path(&id, &repo_path, Some(MAX_SYMBOLS_FILE))
                    .await?
                {
                    PathRead::File(data) => data,
                    PathRead::Directory { .. } => return Err(is_directory(&repo_path)),
                    PathRead::Missing => return Err(path_not_found(rev, &repo_path)),
                };
                let file_path = repo_path.as_internal_file_string();
                let language = symbols::Language::of(file_path);
                let (found, truncated, unavailable) = match outline_input(&data, language) {
                    Ok((language, text)) => {
                        let mut worker = Worker::new(snapshot.project().id, caller);
                        match worker.outline(language, &text, MAX_SYMBOLS).await {
                            Ok((found, truncated)) => (found, truncated, None),
                            Err(Failure::Crashed) => {
                                (Vec::new(), false, Some(NoOutline::Unparsable))
                            }
                            // Another time there may be an answer, so none is kept.
                            Err(failure) => return Err(failure.into()),
                        }
                    }
                    Err(reason) => (Vec::new(), false, Some(reason)),
                };
                Ok::<_, ApiError>(FileSymbols {
                    op_seq: saturating_i64(snapshot.op_seq()),
                    rev: rev.to_owned(),
                    commit_id: id.hex(),
                    path: file_path.to_owned(),
                    language: language.map(|language| language.name().to_owned()),
                    symbols: found
                        .into_iter()
                        .map(|symbol| Symbol {
                            name: symbol.name,
                            kind: symbol.kind,
                            line: saturating_i64(symbol.line),
                        })
                        .collect(),
                    truncated,
                    unavailable,
                })
            },
        )
        .await
}

/// The language and text of a file to outline, or why it has no outline.
fn outline_input(
    data: &FileData,
    language: Option<symbols::Language>,
) -> Result<(symbols::Language, String), NoOutline> {
    match data.kind {
        files::EntryKind::File => {}
        files::EntryKind::Conflict => return Err(NoOutline::Conflict),
        _ => return Err(NoOutline::NotFile),
    }
    let language = language.ok_or(NoOutline::Language)?;
    if data.truncated {
        return Err(NoOutline::TooLarge);
    }
    let text = data.text().ok_or(NoOutline::Binary)?;
    Ok((language, text.to_owned()))
}

/// One changed path. `patch` is a unified diff with a `diff --git` header (its paths quoted as
/// Git quotes them); a binary or `too_large` file, and a patch over [`Limits::max_patch_bytes`]
/// (`patch_too_large`), have none.
///
/// [`Limits::max_patch_bytes`]: crate::server::project::Limits::max_patch_bytes
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub change: Change,
    pub binary: bool,
    /// The new side is a conflict; its patch shows jj's conflict markers, and `conflict` has
    /// its regions while they fit the diff's limit of conflict lines.
    pub conflicted: bool,
    /// Added and deleted lines; 0 for a binary or `too_large` file.
    pub additions: i64,
    pub deletions: i64,
    pub patch: Option<String>,
    /// The patch is longer than the limit; the line counts are kept.
    pub patch_too_large: bool,
    /// A side's content is larger than [`Limits::max_diff_side_bytes`], so it was not read.
    ///
    /// [`Limits::max_diff_side_bytes`]: crate::server::project::Limits::max_diff_side_bytes
    pub too_large: bool,
    pub conflict: Option<ConflictFileView>,
}

/// The changes of a commit (from the merge of its parents), between two commits (`from`), or of a
/// proposal ([`combined`]).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffView {
    pub op_seq: i64,
    /// The commit whose tree the changes start from; `None` for the changes of one commit, and
    /// where those of a proposal start from the merge of several commits.
    pub from: Option<CommitSummary>,
    pub commit: CommitSummary,
    /// At most [`Limits::max_diff_files`] files, in path order.
    ///
    /// [`Limits::max_diff_files`]: crate::server::project::Limits::max_diff_files
    pub files: Vec<DiffFile>,
    /// Changed paths, also those past the listed files.
    pub changed: i64,
    /// The diff stopped before its last changed path, out of time; `changed` counts the paths
    /// up to there.
    pub truncated: bool,
    /// The server does not compare these versions, because that needs a merge past the limits of
    /// [`merges`](crate::server::repo::merges). Nothing else of the diff is known then: it lists no
    /// files, and counts none.
    pub too_complex: bool,
    /// Added and deleted lines of the listed files.
    pub additions: i64,
    pub deletions: i64,
    /// Human-readable input diffs for `flake.lock` and `.tack/pins.lock.json` when changed.
    pub lock_diffs: Vec<LockFileDiff>,
}

pub(crate) fn diff_view(
    op_seq: u64,
    from: Option<CommitSummary>,
    commit: CommitSummary,
    diff: ApiResult<TreeDiff>,
) -> ApiResult<DiffView> {
    let (diff, too_complex) = match diff {
        Err(err) if merges::is_too_complex(&err) => (TreeDiff::default(), true),
        diff => (diff?, false),
    };
    let files: Vec<DiffFile> = diff
        .files
        .into_iter()
        .map(|file| DiffFile {
            path: file.path,
            change: file.change,
            binary: file.binary,
            conflicted: file.conflicted,
            additions: saturating_i64(file.additions),
            deletions: saturating_i64(file.deletions),
            patch: file.patch,
            patch_too_large: file.patch_too_large,
            too_large: file.too_large,
            conflict: file.conflict.map(ConflictFileView::from),
        })
        .collect();
    Ok(DiffView {
        op_seq: saturating_i64(op_seq),
        from,
        commit,
        additions: files.iter().map(|file| file.additions).sum(),
        deletions: files.iter().map(|file| file.deletions).sum(),
        changed: saturating_i64(diff.changed),
        truncated: diff.truncated,
        too_complex,
        files,
        lock_diffs: Vec::new(),
    })
}

/// What the changes of a diff start from.
enum DiffBase<'a> {
    Commit(&'a CommitId),
    /// The merge of the parents of the commit.
    Parents,
    /// The merge of several commits, whose files aren't read here.
    Merge,
}

/// Adds what the inputs of the changed lock files of `view` changed. A lock file that can't be read
/// says so in its card, but a read that fails is no answer.
async fn attach_lock_diffs(
    snapshot: &Snapshot,
    from: DiffBase<'_>,
    to: &CommitId,
    origin: &str,
    view: &mut DiffView,
) -> ApiResult<()> {
    if matches!(from, DiffBase::Merge) {
        return Ok(());
    }
    let both = async |name: &str| {
        if !view.files.iter().any(|file| file.path == name) {
            return Ok(None);
        }
        let old = match from {
            DiffBase::Commit(id) => flake_file(snapshot, id, name).await?,
            DiffBase::Parents | DiffBase::Merge => parents_file(snapshot, to, name).await?,
        };
        Ok::<_, ApiError>(Some((old, flake_file(snapshot, to, name).await?)))
    };
    let flake = both("flake.lock").await?;
    let tack = both(".tack/pins.lock.json").await?;
    if flake.is_none() && tack.is_none() {
        return Ok(());
    }
    let toml = match &tack {
        Some(_) => flake_file(snapshot, to, ".tack/pins.toml").await?,
        None => FlakeFile::Missing,
    };
    let origin = origin.to_owned();
    let project = snapshot.project();
    let timeout = project.limits().revset_timeout;
    view.lock_diffs = job::run(project, Some(timeout), move || {
        let flake = flake.and_then(|(old, new)| lock_diff::diff_flake_lock(&old, &new, &origin));
        let tack =
            tack.and_then(|(old, new)| lock_diff::diff_tack_lock(&old, &new, toml.text(), &origin));
        Ok::<_, ApiError>(flake.into_iter().chain(tack).collect())
    })
    .await?;
    Ok(())
}

/// The changes of the one commit `rev` names, against the merge of its parents.
///
/// Every name of the commit shares one memoized diff.
pub async fn diff(state: &AppState, path: &ProjectPath, rev: &str) -> ApiResult<DiffView> {
    let commit = resolve(state, path, rev).await?.commit;
    let memoized = Memoized::of(state, path).await?;
    let commit_id = commit.commit_id.clone();
    memoized
        .read("diff", &(commit_id.as_str(),), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = full_commit_id(&commit_id, snapshot.repo().store().commit_id_length())?;
            let diff = snapshot.commit_diff(&id).await;
            let mut view = diff_view(snapshot.op_seq(), None, commit, diff)?;
            attach_lock_diffs(
                &snapshot,
                DiffBase::Parents,
                &id,
                &state.auth_runtime.origin,
                &mut view,
            )
            .await?;
            Ok::<_, ApiError>(view)
        })
        .await
}

/// The changes from the tree of `from` to the tree of `to`.
pub async fn compare(
    state: &AppState,
    path: &ProjectPath,
    from: &str,
    to: &str,
) -> ApiResult<DiffView> {
    let from = resolve(state, path, from).await?.commit;
    let to = resolve(state, path, to).await?.commit;
    let memoized = Memoized::of(state, path).await?;
    let (from_id, to_id) = (from.commit_id.clone(), to.commit_id.clone());
    memoized
        .read("compare", &(from_id.as_str(), to_id.as_str()), async {
            let snapshot = state.registry.snapshot(path).await?;
            let len = snapshot.repo().store().commit_id_length();
            let (from_id, to_id) = (full_commit_id(&from_id, len)?, full_commit_id(&to_id, len)?);
            let diff = snapshot.compare(&from_id, &to_id).await;
            let mut view = diff_view(snapshot.op_seq(), Some(from), to, diff)?;
            attach_lock_diffs(
                &snapshot,
                DiffBase::Commit(&from_id),
                &to_id,
                &state.auth_runtime.origin,
                &mut view,
            )
            .await?;
            Ok::<_, ApiError>(view)
        })
        .await
}

/// What the commits of `ranges` (oldest first, at least one) changed together
/// ([`Snapshot::combined_diff`]).
pub(crate) async fn combined(
    state: &AppState,
    path: &ProjectPath,
    ranges: Vec<CommitRange>,
) -> ApiResult<DiffView> {
    let memoized = Memoized::of(state, path).await?;
    let key: Vec<_> = ranges
        .iter()
        .map(|(from, to)| (from.hex(), to.hex()))
        .collect();
    memoized
        .read("combined", &key, async {
            let snapshot = state.registry.snapshot(path).await?;
            let (base, diff) = match snapshot.combined_diff(ranges.clone()).await {
                // The page names the commits whose diff is missing.
                Err(err) if merges::is_too_complex(&err) => {
                    (snapshot.combined_base(ranges.clone()).await?, Err(err))
                }
                diff => diff.map(|(base, diff)| (base, Ok(diff)))?,
            };
            let (_, head) = ranges.last().expect("a combined diff has a range");
            let head_info = snapshot.commit(head).await?;
            let base_info = match &base {
                Some(id) => Some(snapshot.commit(id).await?),
                None => None,
            };
            let mut view = diff_view(
                snapshot.op_seq(),
                base_info.as_ref().map(CommitSummary::from),
                CommitSummary::from(&head_info),
                diff,
            )?;
            attach_lock_diffs(
                &snapshot,
                base.as_ref().map_or(DiffBase::Merge, DiffBase::Commit),
                head,
                &state.auth_runtime.origin,
                &mut view,
            )
            .await?;
            Ok::<_, ApiError>(view)
        })
        .await
}

/// Whether a conflict region is text every side agrees on or a conflict.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Resolved,
    Conflict,
}

/// A stretch of a conflicted file: `resolved` has the `lines` every side agrees on, `conflict`
/// has jj's n + 1 `sides` and n `bases`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRegion {
    pub kind: RegionKind,
    pub lines: Vec<String>,
    pub sides: Vec<ConflictTerm>,
    pub bases: Vec<ConflictTerm>,
}

/// A conflicted file. A `content` or `add-add` conflict has its content as regions; the other
/// kinds have one conflict region whose terms describe their entries.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictFileView {
    pub path: String,
    pub kind: ConflictKind,
    pub regions: Vec<ConflictRegion>,
    /// `regions` is not the whole conflict: its files together are larger than
    /// [`Limits::max_diff_side_bytes`] (no regions), or it has more than
    /// [`Limits::max_conflict_lines`] lines (the regions up to there).
    ///
    /// [`Limits::max_diff_side_bytes`]: crate::server::project::Limits::max_diff_side_bytes
    /// [`Limits::max_conflict_lines`]: crate::server::project::Limits::max_conflict_lines
    pub truncated: bool,
}

impl From<ConflictFileData> for ConflictFileView {
    fn from(data: ConflictFileData) -> Self {
        let regions = data
            .regions
            .into_iter()
            .map(|region| match region {
                conflicts::ConflictRegion::Resolved(lines) => ConflictRegion {
                    kind: RegionKind::Resolved,
                    lines,
                    sides: Vec::new(),
                    bases: Vec::new(),
                },
                conflicts::ConflictRegion::Conflict { sides, bases } => ConflictRegion {
                    kind: RegionKind::Conflict,
                    lines: Vec::new(),
                    sides,
                    bases,
                },
            })
            .collect();
        Self {
            path: data.path,
            kind: data.kind,
            regions,
            truncated: data.truncated,
        }
    }
}

/// The conflicted paths of a commit, in path order.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitConflicts {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit: CommitSummary,
    /// At most [`Limits::max_conflicted_paths`] paths.
    ///
    /// [`Limits::max_conflicted_paths`]: crate::server::project::Limits::max_conflicted_paths
    pub paths: Vec<ConflictSummary>,
    /// The commit has more conflicted paths than `paths`.
    pub truncated: bool,
}

/// One conflicted file of a commit.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictDetail {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit: CommitSummary,
    pub file: ConflictFileView,
}

/// The conflicted paths of the one commit `rev` names.
pub async fn conflicts(
    state: &AppState,
    path: &ProjectPath,
    rev: &str,
) -> ApiResult<CommitConflicts> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("conflicts", &(rev,), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            let listed = snapshot.conflicted_paths(&id).await?;
            Ok::<_, ApiError>(CommitConflicts {
                op_seq: saturating_i64(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                paths: listed.paths,
                truncated: listed.truncated,
            })
        })
        .await
}

/// The conflict at `file_path` of the one commit `rev` names; `path_not_conflicted` when the
/// path is absent, resolved, or a directory.
pub async fn conflict(
    state: &AppState,
    path: &ProjectPath,
    rev: &str,
    file_path: &str,
) -> ApiResult<ConflictDetail> {
    let repo_path = repo_path(file_path)?;
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read(
            "conflict",
            &(rev, repo_path.as_internal_file_string()),
            async {
                let snapshot = state.registry.snapshot(path).await?;
                let id = snapshot.resolve(rev).await?;
                let info = snapshot.commit(&id).await?;
                let file = snapshot
                    .conflict_file(&id, &repo_path)
                    .await?
                    .ok_or_else(|| {
                        ApiError::not_found(
                            "path_not_conflicted",
                            format!(
                                "{rev} has no conflict at {:?}",
                                repo_path.as_internal_file_string()
                            ),
                        )
                    })?;
                Ok::<_, ApiError>(ConflictDetail {
                    op_seq: saturating_i64(snapshot.op_seq()),
                    rev: rev.to_owned(),
                    commit: CommitSummary::from(&info),
                    file: file.into(),
                })
            },
        )
        .await
}

/// Most bytes of `flake.nix` or `flake.lock` that a flake read parses.
pub const MAX_FLAKE_FILE: usize = shelter_proto::pins::MAX_LOCK_FILE_BYTES;

/// One recently published trunk build artifact in the project's Nix binary cache.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedBuildSummary {
    pub commit_id: String,
    pub attr: String,
    pub system: String,
    pub store_path: String,
    pub nar_size: i64,
    pub created_at: i64,
}

/// Live summary of a project's signed Nix binary cache (`shelter_nars` + `shelter_builds`).
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BinaryCacheSummary {
    pub nar_count: i64,
    pub build_count: i64,
    pub builds_bytes: i64,
    pub recent_builds: Vec<CachedBuildSummary>,
}

/// The flake in the root directory of a commit. Whatever keeps a file from being read (a
/// conflict, binary content, a size over [`MAX_FLAKE_FILE`], a JSON or syntax error) is one of
/// the `problems`, each naming its file.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlakeView {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit: CommitSummary,
    /// `flake.nix`, when the commit has it and it could be read.
    pub nix: Option<FlakeNix>,
    /// `flake.lock`, when the commit has it and it could be read.
    pub lock: Option<FlakeLock>,
    /// `.tack/pins.toml` and `.tack/pins.lock.json`, when the commit has a Tack pinset.
    pub tack: Option<TackView>,
    /// Root Nix entrypoint that sandbox CI can evaluate (`flake.nix`, `ci.nix`, or `default.nix`).
    pub entrypoint: Option<String>,
    /// The `trusted-public-keys` line of the project's Nix binary cache, so the page shows the
    /// key an operator pins instead of naming where to find it.
    pub cache_public_key: String,
    /// Live counts and recent published builds in the project's binary cache.
    pub cache_summary: BinaryCacheSummary,
    pub problems: Vec<String>,
}

/// A file of a flake: absent, present but unreadable (the problem, naming the file), or its
/// text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlakeFile {
    Missing,
    Unreadable(String),
    Text(String),
}

impl FlakeFile {
    pub(crate) fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Missing | Self::Unreadable(_) => None,
        }
    }
}

/// The text of `name` in the root directory of `id`, or its problem.
pub(crate) async fn flake_file(
    snapshot: &Snapshot,
    id: &CommitId,
    name: &str,
) -> ApiResult<FlakeFile> {
    let path = repo_path(name)?;
    let file = snapshot.read_path(id, &path, Some(MAX_FLAKE_FILE));
    Ok(read_flake_file(file.await?, name))
}

/// Like [`flake_file`], but in the merge of the parents of `id`.
async fn parents_file(snapshot: &Snapshot, id: &CommitId, name: &str) -> ApiResult<FlakeFile> {
    let path = repo_path(name)?;
    let file = snapshot.read_parents_path(id, &path, Some(MAX_FLAKE_FILE));
    Ok(read_flake_file(file.await?, name))
}

fn read_flake_file(read: PathRead, name: &str) -> FlakeFile {
    let problem = match read {
        PathRead::Missing => return FlakeFile::Missing,
        PathRead::Directory { .. } => "is a directory".to_owned(),
        PathRead::File(data) => match data.kind {
            files::EntryKind::Conflict => "is conflicted, so it is not read".to_owned(),
            files::EntryKind::Symlink => "is a symbolic link, which is not followed".to_owned(),
            files::EntryKind::Submodule | files::EntryKind::Directory => "is not a file".to_owned(),
            files::EntryKind::File if data.truncated => {
                format!("is larger than {MAX_FLAKE_FILE} bytes, so it is not read")
            }
            files::EntryKind::File => match files::text(&data.bytes) {
                Some(text) => return FlakeFile::Text(text.to_owned()),
                None => "is binary, not UTF-8 text".to_owned(),
            },
        },
    };
    FlakeFile::Unreadable(format!("{name} {problem}"))
}

/// The flake or Tack pinset of the one commit `rev` (default [`DEFAULT_FILES_REV`]) names;
/// `None` when its root directory has none of `flake.nix`, `flake.lock`, `.tack/pins.toml`, or
/// `.tack/pins.lock.json`. Files are parsed as a job of the project, within its revset timeout,
/// off the async workers.
pub async fn flake(
    state: &AppState,
    path: &ProjectPath,
    rev: Option<&str>,
) -> ApiResult<Option<FlakeView>> {
    let rev = rev
        .filter(|rev| !rev.trim().is_empty())
        .unwrap_or(DEFAULT_FILES_REV);
    let memoized = Memoized::of(state, path).await?;
    let view: Option<FlakeView> = memoized
        .read("flake", &(rev,), async {
            let snapshot = state.registry.snapshot(path).await?;
            let id = snapshot.resolve(rev).await?;
            let nix_file = flake_file(&snapshot, &id, "flake.nix").await?;
            let lock_file = flake_file(&snapshot, &id, "flake.lock").await?;
            let tack_toml_file = flake_file(&snapshot, &id, ".tack/pins.toml").await?;
            let tack_lock_file = flake_file(&snapshot, &id, ".tack/pins.lock.json").await?;
            let has_flake = !matches!(
                (&nix_file, &lock_file),
                (FlakeFile::Missing, FlakeFile::Missing)
            );
            let has_tack = !matches!(
                (&tack_toml_file, &tack_lock_file),
                (FlakeFile::Missing, FlakeFile::Missing)
            );
            if !has_flake && !has_tack {
                return Ok(None);
            }
            let mut problems = Vec::new();
            if has_flake && matches!(nix_file, FlakeFile::Missing) {
                problems.push("flake.lock has no flake.nix beside it".to_owned());
            }
            if has_tack && matches!(tack_toml_file, FlakeFile::Missing) {
                problems.push(".tack/pins.lock.json has no .tack/pins.toml beside it".to_owned());
            }
            let mut text = |file: FlakeFile| match file {
                FlakeFile::Text(text) => Some(text),
                FlakeFile::Unreadable(problem) => {
                    problems.push(problem);
                    None
                }
                FlakeFile::Missing => None,
            };
            let (nix_text, lock_text) = (text(nix_file), text(lock_file));
            let (tack_toml_text, tack_lock_text) = (text(tack_toml_file), text(tack_lock_file));
            let entrypoint = if nix_text.is_some() {
                Some("flake.nix".to_owned())
            } else if tack_toml_text.is_some() {
                let mut found_entry = None;
                for candidate in ["ci.nix", "default.nix"] {
                    if matches!(
                        snapshot
                            .read_path(&id, &repo_path(candidate)?, Some(1))
                            .await?,
                        PathRead::File(file) if file.kind == files::EntryKind::File
                    ) {
                        found_entry = Some(candidate.to_owned());
                        break;
                    }
                }
                found_entry
            } else {
                None
            };
            let project = snapshot.project();
            let timeout = project.limits().revset_timeout;
            let origin = state.auth_runtime.origin.clone();
            let (nix, lock, tack, found) = job::run(project, Some(timeout), move || {
                let mut found = Vec::new();
                let nix = nix_text.map(|text| {
                    let (nix, problems) = flake::parse_nix(&text);
                    found.extend(
                        problems
                            .into_iter()
                            .map(|problem| format!("flake.nix {problem}")),
                    );
                    nix
                });
                let lock = lock_text.and_then(|text| match flake::parse_lock(&text) {
                    Ok((lock, problems)) => {
                        found.extend(
                            problems
                                .into_iter()
                                .map(|problem| format!("flake.lock {problem}")),
                        );
                        Some(lock)
                    }
                    Err(err) => {
                        found.push(format!("flake.lock {err}"));
                        None
                    }
                });
                let tack_config =
                    tack_toml_text.and_then(|text| match tack::parse_pins_toml(&text) {
                        Ok((config, problems)) => {
                            found.extend(
                                problems
                                    .into_iter()
                                    .map(|problem| format!(".tack/pins.toml {problem}")),
                            );
                            Some(config)
                        }
                        Err(err) => {
                            found.push(format!(".tack/pins.toml {err}"));
                            None
                        }
                    });
                let tack_lock =
                    tack_lock_text.and_then(|text| match tack::parse_pins_lock(&text) {
                        Ok((lock, problems)) => {
                            found.extend(
                                problems
                                    .into_iter()
                                    .map(|problem| format!(".tack/pins.lock.json {problem}")),
                            );
                            Some(lock)
                        }
                        Err(err) => {
                            found.push(format!(".tack/pins.lock.json {err}"));
                            None
                        }
                    });
                let mut tack = (has_tack || tack_config.is_some() || tack_lock.is_some())
                    .then_some(TackView {
                        config: tack_config,
                        lock: tack_lock,
                    });
                if let Some(view) = tack.as_mut() {
                    tack::resolve_shelter_projects(view, &origin);
                }
                Ok::<_, ApiError>((nix, lock, tack, found))
            })
            .await?;
            problems.extend(found);
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(Some(FlakeView {
                op_seq: saturating_i64(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                nix,
                lock,
                tack,
                entrypoint,
                cache_public_key: String::new(),
                cache_summary: BinaryCacheSummary::default(),
                problems,
            }))
        })
        .await?;
    let Some(mut view) = view else {
        return Ok(None);
    };
    // A build changes these without an operation, so they are no part of the memoized read.
    let project = state.registry.get(path).await?;
    let key = state.nix_cache.key(&project_id(&project)).await?;
    view.cache_public_key = key.public_key();
    view.cache_summary = cache_summary(&project).await?;
    Ok(Some(view))
}

/// The binary cache of `project` now.
async fn cache_summary(project: &Project) -> ApiResult<BinaryCacheSummary> {
    let (nar_count, build_count, builds_bytes, recent) =
        project.storage.read_cache_summary(project.id, 8).await?;
    let recent_builds = recent
        .into_iter()
        .map(
            |(commit_id, attr, system, store_path, nar_size, created_at)| CachedBuildSummary {
                commit_id,
                attr,
                system,
                store_path,
                nar_size,
                created_at,
            },
        )
        .collect();
    Ok(BinaryCacheSummary {
        nar_count,
        build_count,
        builds_bytes,
        recent_builds,
    })
}

/// Development only: `SHELTER_DEV_READ_DELAY_MS` holds back the reads of the Overview, Code, and
/// Flake sections by that many milliseconds, so their loading states can be seen on
/// a fast machine. Release builds ignore it.
async fn dev_read_delay() {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("SHELTER_DEV_READ_DELAY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
    }
}

/// The bookmarks and tags of the project at `path`.
#[treat::rpc]
pub async fn project_refs(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
) -> ApiResult<ProjectRefs> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::within(&permit, refs(state, &path)).await
}

/// The one commit that `rev` names in the project at `path`.
#[treat::rpc]
pub async fn resolve_revision(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    rev: String,
) -> ApiResult<CommitView> {
    let (path, permit) = visitors::page_read_at(state, &visitor, &path, Some(&rev)).await?;
    visitors::within(&permit, resolve(state, &path, &rev)).await
}

/// One page of the commits of `revset` (default: every visible commit) in the project at
/// `path`, after the first `offset`.
#[treat::rpc]
pub async fn project_log(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    revset: Option<String>,
    offset: Option<u32>,
    limit: Option<u32>,
) -> ApiResult<LogPage> {
    dev_read_delay().await;
    let offset = offset.map_or(0, |offset| offset as usize);
    let limit = limit.map(|limit| limit as usize);
    log(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        revset.as_deref(),
        offset,
        limit,
    )
    .await
}

/// One page of the commits of `revset` (default: every visible commit) in the project at `path`
/// that change the path `file` or a path below it (`""` for every path), after the first
/// `offset`, as `jj log -r REVSET FILE` lists them. `count` is the size of that narrowed log
/// when it is cheap to count.
#[treat::rpc]
pub async fn file_log(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    revset: Option<String>,
    file: String,
    offset: Option<u32>,
    limit: Option<u32>,
) -> ApiResult<LogPage> {
    dev_read_delay().await;
    let offset = offset.map_or(0, |offset| offset as usize);
    let limit = limit.map(|limit| limit as usize);
    path_log(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        revset.as_deref(),
        &file,
        offset,
        limit,
    )
    .await
}

/// The declarations (functions, types, modules, constants…) of the file `file` of the one commit
/// `rev` names in the project at `path`, in file order with 1-based line numbers, from its
/// syntax tree ([`symbols`]). Files of other languages, and binary, conflicted or large ones, have
/// none (`unavailable` says why).
#[treat::rpc]
pub async fn file_symbols(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
    file: String,
) -> ApiResult<FileSymbols> {
    file_symbols_at(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        &rev,
        &file,
        Some(&signed_in.user().id),
    )
    .await
}

/// The commit with the full ID `commit_id` in the project at `path`.
#[treat::rpc]
pub async fn commit_detail(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    commit_id: String,
) -> ApiResult<CommitView> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    visitors::check_commit(state, visitor.id(), &path, &commit_id)
        .await
        .inspect_err(|_| visitor.fail_page())?;
    visitors::within(&permit, commit(state, &path, &commit_id)).await
}

/// The path `file` (`""` for the root) of the revision `rev` (default: the default bookmark) in
/// the project at `path`: a directory's entries or a file. Browsers call it too: the Code page's
/// file tree reads a directory when it is opened.
#[treat::rpc(browser)]
pub async fn browse_files(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    rev: Option<String>,
    file: String,
) -> ApiResult<PathView> {
    let (path, permit) = visitors::page_read_at(state, &visitor, &path, rev.as_deref()).await?;
    dev_read_delay().await;
    visitors::within(&permit, browse(state, &path, rev.as_deref(), &file)).await
}

/// The README of the default bookmark of the project at `path`, if it has a text one.
#[treat::rpc]
pub async fn project_readme(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
) -> ApiResult<Option<ReadmeView>> {
    let (path, permit) = visitors::page_read(state, &visitor, &path).await?;
    dev_read_delay().await;
    visitors::within(&permit, readme(state, &path)).await
}

/// The changes of the one commit `rev` names in the project at `path`, against the merge of its
/// parents, as `jj diff -r` shows them.
#[treat::rpc]
pub async fn revision_diff(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    rev: String,
) -> ApiResult<DiffView> {
    let (path, permit) = visitors::page_read_at(state, &visitor, &path, Some(&rev)).await?;
    visitors::within(&permit, diff(state, &path, &rev)).await
}

/// The changes from `from` to `to` in the project at `path`, as `jj diff --from --to` shows
/// them.
#[treat::rpc]
pub async fn compare_revisions(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    from: String,
    to: String,
) -> ApiResult<DiffView> {
    compare(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        &from,
        &to,
    )
    .await
}

/// The conflicted paths of the one commit `rev` names in the project at `path`, with the kind of
/// each conflict.
#[treat::rpc]
pub async fn commit_conflicts(
    state: &AppState,
    signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
) -> ApiResult<CommitConflicts> {
    conflicts(
        state,
        &access::project_path(state, &signed_in.user().id, &path).await?,
        &rev,
    )
    .await
}

/// The conflict at `file` of the one commit `rev` names in the project at `path`: its kind and
/// its content as resolved and conflicted regions.
#[treat::rpc]
pub async fn conflict_file(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    rev: String,
    file: String,
) -> ApiResult<ConflictDetail> {
    let (path, permit) = visitors::page_read_at(state, &visitor, &path, Some(&rev)).await?;
    visitors::within(&permit, conflict(state, &path, &rev, &file)).await
}

/// The flake of the one commit `rev` names (default: the default bookmark) in the project at
/// `path`: `flake.lock`'s input graph and the literal parts of `flake.nix`, without evaluating
/// anything. `None` when the commit has neither file.
#[treat::rpc]
pub async fn flake_info(
    state: &AppState,
    visitor: treat::extract::Extract<Visitor>,
    path: String,
    rev: Option<String>,
) -> ApiResult<Option<FlakeView>> {
    let (path, permit) = visitors::page_read_at(state, &visitor, &path, rev.as_deref()).await?;
    dev_read_delay().await;
    visitors::within(&permit, flake(state, &path, rev.as_deref())).await
}
