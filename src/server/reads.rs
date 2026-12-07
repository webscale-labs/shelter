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
//! Access: every signed-in user (RPCs, [`SignedIn`]) and every API caller (REST, cookie session
//! or bearer token) may read every project, as projects have no visibility setting yet.

use chrono::DateTime;
use chrono::Utc;
use jj_lib::backend;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use std::sync::Arc;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::cache;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::flake;
use crate::server::flake::FlakeLock;
use crate::server::flake::FlakeNix;
use crate::server::project::Caches;
use crate::server::project::Project;
use crate::server::repo::conflicts;
use crate::server::repo::conflicts::ConflictFileData;
use crate::server::repo::diffs::Change;
use crate::server::repo::diffs::TreeDiff;
use crate::server::repo::files;
use crate::server::repo::files::FileData;
use crate::server::repo::files::PathRead;
use crate::server::repo::snapshot::CommitInfo;
use crate::server::repo::snapshot::NamedRef;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::symbols;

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

fn op_seq(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

/// Parses a project path from a client.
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
/// Reads answer their DTO; a failed read answers its error directly, and nothing is stored, so
/// the next caller runs it again (an error, such as a timeout, is not deterministic). A read
/// whose result depends on more than its arguments and the operation — none below — must not
/// run through this.
struct Memoized {
    project: Arc<Project>,
    op_seq: u64,
    cache_id: u64,
    caches: Arc<Caches>,
}

impl Memoized {
    /// The state of the reads of the project at `path`, snapshot once for a request.
    async fn of(state: &AppState, path: &ProjectPath) -> ApiResult<Self> {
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
    /// this request, so a later operation answers through another entry, and an error answers
    /// directly, with nothing stored.
    async fn read<T, A, F, E>(&self, method: &'static str, args: &A, read: F) -> ApiResult<T>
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
        let key = cache::ReadKey {
            project: self.project.id.clone(),
            method,
            args: serde_json::to_string(args).map_err(ApiError::internal)?,
        };
        let op_seq = self.op_seq;
        let cache_id = self.cache_id;
        let mut read = Some(read);
        let mut failed = None;
        let answer = self
            .caches
            .reads
            .once(key, op_seq, cache_id, async {
                let read = read.take().expect("the read runs once");
                let value = match read.await {
                    Ok(value) => value,
                    Err(err) => {
                        failed = Some(err.into());
                        return None;
                    }
                };
                match serde_json::to_value(&value) {
                    Ok(json) => Some(json),
                    Err(err) => {
                        failed = Some(ApiError::internal(format!(
                            "a memoized read lost its shape: {err}"
                        )));
                        None
                    }
                }
            })
            .await;
        match (answer, failed) {
            (Some(json), _) => serde_json::from_value(json).map_err(|err| {
                ApiError::internal(format!("a memoized read lost its shape: {err}"))
            }),
            (None, Some(err)) => Err(err),
            // Another caller's fill answered this key at another operation: run the read here.
            (None, None) => read
                .take()
                .expect("the read runs once")
                .await
                .map_err(Into::into),
        }
    }
}

/// The bookmarks and tags of the project at `path`.
pub async fn refs(state: &AppState, path: &ProjectPath) -> ApiResult<ProjectRefs> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("refs", &(), async {
            let snapshot = state.registry.snapshot(path, None).await?;
            let refs = snapshot.refs();
            Ok::<_, ApiError>(ProjectRefs {
                op_seq: op_seq(snapshot.op_seq()),
                bookmarks: refs.bookmarks.iter().map(RefSummary::from).collect(),
                tags: refs.tags.iter().map(RefSummary::from).collect(),
                default_bookmark: snapshot.project().config.default_bookmark.clone(),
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
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(CommitView {
                op_seq: op_seq(snapshot.op_seq()),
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
    let file = file.map(|file| file.as_internal_file_string().to_owned());
    memoized
        .read("log", &(revset, &file, offset, limit), async {
            let file = file
                .as_deref()
                .map(RepoPathBuf::from_internal_string)
                .transpose()
                .map_err(|_| ApiError::bad_request("bad_path", "invalid path"))?;
            let file = file.as_deref();
            let snapshot = state.registry.snapshot(path, None).await?;
            let read = snapshot.log(revset, file, offset, limit).await?;
            let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
            Ok::<_, ApiError>(LogPage {
                op_seq: op_seq(snapshot.op_seq()),
                revset: revset.to_owned(),
                offset: count(offset),
                commits: read.page.items.iter().map(CommitSummary::from).collect(),
                more: read.page.more,
                count: read.count.map(count),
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
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = full_commit_id(commit_id, snapshot.repo().store().commit_id_length())?;
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(CommitView {
                op_seq: op_seq(snapshot.op_seq()),
                commit: CommitSummary::from(&info),
            })
        })
        .await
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

/// What a path is.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
    Submodule,
    /// A conflict jj could not resolve.
    Conflict,
}

impl From<files::EntryKind> for EntryKind {
    fn from(kind: files::EntryKind) -> Self {
        match kind {
            files::EntryKind::Directory => Self::Directory,
            files::EntryKind::File => Self::File,
            files::EntryKind::Symlink => Self::Symlink,
            files::EntryKind::Submodule => Self::Submodule,
            files::EntryKind::Conflict => Self::Conflict,
        }
    }
}

/// One entry of a directory.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeEntry {
    pub name: String,
    pub kind: EntryKind,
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
    pub kind: EntryKind,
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

/// A file's whole content, for the raw endpoint.
pub struct RawFile {
    pub commit_id: CommitId,
    pub bytes: bytes::Bytes,
}

/// A repository path from a client: `/`-separated, `""` for the root. `.` and `..` components
/// are refused: no tree holds them.
fn repo_path(text: &str) -> ApiResult<RepoPathBuf> {
    let trimmed = text.trim_matches('/');
    let bad = || ApiError::bad_request("bad_path", format!("invalid path {text:?}"));
    if trimmed
        .split('/')
        .any(|component| component == "." || component == "..")
    {
        return Err(bad());
    }
    RepoPathBuf::from_internal_string(trimmed).map_err(|_| bad())
}

fn file_view(data: FileData) -> FileView {
    let text = match data.kind {
        files::EntryKind::File | files::EntryKind::Conflict | files::EntryKind::Symlink
            if !data.too_large =>
        {
            files::text(&data.bytes, data.truncated).map(str::to_owned)
        }
        _ => None,
    };
    let has_content = !data.bytes.is_empty();
    FileView {
        kind: data.kind.into(),
        executable: data.executable,
        size: i64::try_from(data.size).unwrap_or(i64::MAX),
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
    let file_path = repo_path(file_path)?.as_internal_file_string().to_owned();
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("browse", &(rev, &file_path), async {
            let repo_path = repo_path(&file_path)?;
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            let max_text = state.registry.limits().max_file_text;
            let (entries, entries_truncated, file) =
                match snapshot.read_path(&id, &repo_path, Some(max_text)).await? {
                    PathRead::Missing => {
                        return Err(ApiError::not_found(
                            "path_not_found",
                            format!(
                                "{rev} has no path {:?}",
                                repo_path.as_internal_file_string()
                            ),
                        ));
                    }
                    PathRead::Directory { entries, truncated } => (
                        Some(
                            entries
                                .into_iter()
                                .map(|entry| TreeEntry {
                                    name: entry.name,
                                    kind: entry.kind.into(),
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
                op_seq: op_seq(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                path: repo_path.as_internal_file_string().to_owned(),
                entries,
                entries_truncated,
                file,
            })
        })
        .await
}

/// The README in the root directory of the project's default bookmark, if it has a text one.
pub async fn readme(state: &AppState, path: &ProjectPath) -> ApiResult<Option<ReadmeView>> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("readme", &(), async {
            let snapshot = state.registry.snapshot(path, None).await?;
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
            let Some(text) = files::text(&data.bytes, truncated).map(str::to_owned) else {
                return Ok(None);
            };
            let info = snapshot.commit(&id).await?;
            let lower = entry.name.to_ascii_lowercase();
            Ok::<_, ApiError>(Some(ReadmeView {
                op_seq: op_seq(snapshot.op_seq()),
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
    let snapshot = state.registry.snapshot(path, None).await?;
    let commit_id = snapshot.resolve(rev).await?;
    match snapshot.read_path(&commit_id, &repo_path, None).await? {
        PathRead::File(data) if data.too_large => Err(ApiError::conflict(
            "conflict_too_large",
            format!("the conflict at {file_path:?} is too large to materialize"),
        )),
        PathRead::File(data) => Ok(RawFile {
            commit_id,
            bytes: data.bytes,
        }),
        PathRead::Directory { .. } => Err(ApiError::bad_request(
            "is_directory",
            format!("{file_path:?} is a directory"),
        )),
        PathRead::Missing => Err(ApiError::not_found(
            "path_not_found",
            format!("{rev} has no path {file_path:?}"),
        )),
    }
}

/// Most bytes of a file that a symbol outline reads; a larger file has none (`too_large`).
pub const MAX_SYMBOLS_FILE: usize = 512 << 10;

/// Most symbols of an outline; the rest are dropped (`truncated`).
pub const MAX_SYMBOLS: usize = 1_000;

/// What a symbol declares.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolKind {
    Module,
    Struct,
    Class,
    Enum,
    Trait,
    Interface,
    Type,
    Impl,
    Fn,
    Const,
}

impl From<symbols::Kind> for SymbolKind {
    fn from(kind: symbols::Kind) -> Self {
        match kind {
            symbols::Kind::Module => Self::Module,
            symbols::Kind::Struct => Self::Struct,
            symbols::Kind::Class => Self::Class,
            symbols::Kind::Enum => Self::Enum,
            symbols::Kind::Trait => Self::Trait,
            symbols::Kind::Interface => Self::Interface,
            symbols::Kind::Type => Self::Type,
            symbols::Kind::Impl => Self::Impl,
            symbols::Kind::Fn => Self::Fn,
            symbols::Kind::Const => Self::Const,
        }
    }
}

/// One declaration of a file.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: SymbolKind,
    /// 1-based, as the code view numbers lines.
    pub line: i64,
}

/// Why a file has no outline.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoOutline {
    /// No matcher for the file's language (see [`crate::server::symbols`]).
    Language,
    /// Its content is not text.
    Binary,
    /// It is larger than [`MAX_SYMBOLS_FILE`].
    TooLarge,
    /// It is conflicted.
    Conflict,
    /// It is a symlink or a submodule.
    NotFile,
}

/// The declarations of a file, in file order. They come from a per-language line matcher, not a
/// parser ([`crate::server::symbols`]).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSymbols {
    pub op_seq: i64,
    /// The revision as asked for.
    pub rev: String,
    pub commit_id: String,
    pub path: String,
    /// The language whose matcher read the file.
    pub language: Option<String>,
    /// At most [`MAX_SYMBOLS`].
    pub symbols: Vec<Symbol>,
    /// The file has more symbols than `symbols`.
    pub truncated: bool,
    /// Why there is no outline; `symbols` is empty then.
    pub unavailable: Option<NoOutline>,
}

/// The declarations of the file `file_path` of the one commit `rev` names. A directory is
/// `is_directory`, an absent path `path_not_found`.
pub async fn file_symbols_at(
    state: &AppState,
    path: &ProjectPath,
    rev: &str,
    file_path: &str,
) -> ApiResult<FileSymbols> {
    let file_path = repo_path(file_path)?.as_internal_file_string().to_owned();
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("file_symbols", &(rev, &file_path), async {
            let repo_path = repo_path(&file_path)?;
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let data = match snapshot
                .read_path(&id, &repo_path, Some(MAX_SYMBOLS_FILE))
                .await?
            {
                PathRead::File(data) => data,
                PathRead::Directory { .. } => {
                    return Err(ApiError::bad_request(
                        "is_directory",
                        format!("{file_path:?} is a directory"),
                    ));
                }
                PathRead::Missing => {
                    return Err(ApiError::not_found(
                        "path_not_found",
                        format!("{rev} has no path {file_path:?}"),
                    ));
                }
            };
            let language = symbols::Language::of(&file_path);
            let text = match data.kind {
                files::EntryKind::File => {
                    files::text(&data.bytes, data.truncated).map(str::to_owned)
                }
                _ => None,
            };
            let unavailable = match data.kind {
                files::EntryKind::Conflict => Some(NoOutline::Conflict),
                files::EntryKind::File => None,
                _ => Some(NoOutline::NotFile),
            }
            .or_else(|| language.is_none().then_some(NoOutline::Language))
            .or_else(|| data.truncated.then_some(NoOutline::TooLarge))
            .or_else(|| text.is_none().then_some(NoOutline::Binary));
            let (found, truncated) = match (unavailable, language, text) {
                (None, Some(language), Some(text)) => {
                    let timeout = snapshot.project().limits().revset_timeout;
                    crate::server::repo::job::run(snapshot.project(), Some(timeout), move || {
                        Ok::<_, ApiError>(symbols::outline(language, &text, MAX_SYMBOLS))
                    })
                    .await?
                }
                _ => (Vec::new(), false),
            };
            Ok::<_, ApiError>(FileSymbols {
                op_seq: op_seq(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit_id: id.hex(),
                path: file_path.clone(),
                language: language.map(|language| language.name().to_owned()),
                symbols: found
                    .into_iter()
                    .map(|symbol| Symbol {
                        name: symbol.name,
                        kind: symbol.kind.into(),
                        line: i64::try_from(symbol.line).unwrap_or(i64::MAX),
                    })
                    .collect(),
                truncated,
                unavailable,
            })
        })
        .await
}

/// How a path changed.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileChange {
    Added,
    Modified,
    Deleted,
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
    pub change: FileChange,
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

/// The changes of a commit (from the merge of its parents) or between two commits (`from`).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffView {
    pub op_seq: i64,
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
    /// Added and deleted lines of the listed files.
    pub additions: i64,
    pub deletions: i64,
}

pub(crate) fn diff_view(
    op_seq: u64,
    from: Option<CommitSummary>,
    commit: CommitSummary,
    diff: TreeDiff,
) -> DiffView {
    let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
    let files: Vec<DiffFile> = diff
        .files
        .into_iter()
        .map(|file| DiffFile {
            path: file.path,
            change: match file.change {
                Change::Added => FileChange::Added,
                Change::Modified => FileChange::Modified,
                Change::Deleted => FileChange::Deleted,
            },
            binary: file.binary,
            conflicted: file.conflicted,
            additions: count(file.additions),
            deletions: count(file.deletions),
            patch: file.patch,
            patch_too_large: file.patch_too_large,
            too_large: file.too_large,
            conflict: file.conflict.map(ConflictFileView::from),
        })
        .collect();
    DiffView {
        op_seq: self::op_seq(op_seq),
        from,
        commit,
        additions: files.iter().map(|file| file.additions).sum(),
        deletions: files.iter().map(|file| file.deletions).sum(),
        changed: count(diff.changed),
        truncated: diff.truncated,
        files,
    }
}

/// The changes of the one commit `rev` names, against the merge of its parents.
pub async fn diff(state: &AppState, path: &ProjectPath, rev: &str) -> ApiResult<DiffView> {
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("diff", &(rev,), async {
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            let diff = snapshot.commit_diff(&id).await?;
            Ok::<_, ApiError>(diff_view(
                snapshot.op_seq(),
                None,
                CommitSummary::from(&info),
                diff,
            ))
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
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("compare", &(from, to), async {
            let snapshot = state.registry.snapshot(path, None).await?;
            let from_id = snapshot.resolve(from).await?;
            let to_id = snapshot.resolve(to).await?;
            let from_info = snapshot.commit(&from_id).await?;
            let to_info = snapshot.commit(&to_id).await?;
            let diff = snapshot.compare(&from_id, &to_id).await?;
            Ok::<_, ApiError>(diff_view(
                snapshot.op_seq(),
                Some(CommitSummary::from(&from_info)),
                CommitSummary::from(&to_info),
                diff,
            ))
        })
        .await
}

/// What a conflicted path disagrees about, as `ConflictView`'s `fileConflict` names it (see
/// [`crate::server::repo::conflicts`] for the rules).
#[treat::schema(rename_all = "kebab-case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Files whose contents differ.
    Content,
    /// A side deletes what another side keeps.
    ModifyDelete,
    /// Every side added the file; there is no base.
    AddAdd,
    /// A file is binary.
    Binary,
    /// Only the executable bits differ.
    Executable,
    /// Different kinds of entries (file, symlink, directory, submodule), or symlinks or
    /// submodules with different targets.
    Type,
}

impl From<conflicts::ConflictKind> for ConflictKind {
    fn from(kind: conflicts::ConflictKind) -> Self {
        match kind {
            conflicts::ConflictKind::Content => Self::Content,
            conflicts::ConflictKind::ModifyDelete => Self::ModifyDelete,
            conflicts::ConflictKind::AddAdd => Self::AddAdd,
            conflicts::ConflictKind::Binary => Self::Binary,
            conflicts::ConflictKind::Executable => Self::Executable,
            conflicts::ConflictKind::Type => Self::Type,
        }
    }
}

/// Whether a conflict region is text every side agrees on or a conflict.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Resolved,
    Conflict,
}

/// One term of a conflict: a side or a base. `label` is jj's label of the term; when it names
/// a commit (`qpvuntsm 90bbf324 "Fix the parser" (rebase destination)`), its change ID, commit ID
/// (as short as jj wrote them) and description are read out of it. `lines` have no terminators:
/// no trailing `""` for a final newline, none for an empty term; a carriage return stays. A
/// content term without a final newline has ` (no terminating newline)` at the end of its label,
/// as in jj's markers. A term of a file-level conflict holds one line describing the entry.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictTerm {
    pub label: String,
    pub change_id: Option<String>,
    pub commit_id: Option<String>,
    pub description: Option<String>,
    pub lines: Vec<String>,
}

impl From<conflicts::ConflictTerm> for ConflictTerm {
    fn from(term: conflicts::ConflictTerm) -> Self {
        Self {
            label: term.label,
            change_id: term.change_id,
            commit_id: term.commit_id,
            description: term.description,
            lines: term.lines,
        }
    }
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
        let terms = |terms: Vec<conflicts::ConflictTerm>| {
            terms.into_iter().map(ConflictTerm::from).collect()
        };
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
                    sides: terms(sides),
                    bases: terms(bases),
                },
            })
            .collect();
        Self {
            path: data.path,
            kind: data.kind.into(),
            regions,
            truncated: data.truncated,
        }
    }
}

/// One conflicted path of a commit.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictedPath {
    pub path: String,
    pub kind: ConflictKind,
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
    pub paths: Vec<ConflictedPath>,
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
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let info = snapshot.commit(&id).await?;
            let listed = snapshot.conflicted_paths(&id).await?;
            let paths = listed
                .paths
                .into_iter()
                .map(|summary| ConflictedPath {
                    path: summary.path,
                    kind: summary.kind.into(),
                })
                .collect();
            Ok::<_, ApiError>(CommitConflicts {
                op_seq: op_seq(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                paths,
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
    let file_path = repo_path(file_path)?.as_internal_file_string().to_owned();
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("conflict", &(rev, &file_path), async {
            let repo_path = repo_path(&file_path)?;
            let snapshot = state.registry.snapshot(path, None).await?;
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
                op_seq: op_seq(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                file: file.into(),
            })
        })
        .await
}

/// Most bytes of `flake.nix` or `flake.lock` that a flake read parses.
pub const MAX_FLAKE_FILE: usize = 1 << 20;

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
    pub problems: Vec<String>,
}

/// A file of a flake: absent, present but unreadable (a problem says why), or its text.
enum FlakeFile {
    Missing,
    Unreadable,
    Text(String),
}

/// The text of `name` in the root directory of `id`, or a problem.
async fn flake_file(
    snapshot: &Snapshot,
    id: &CommitId,
    name: &str,
    problems: &mut Vec<String>,
) -> ApiResult<FlakeFile> {
    let problem = match snapshot
        .read_path(id, &repo_path(name)?, Some(MAX_FLAKE_FILE))
        .await?
    {
        PathRead::Missing => return Ok(FlakeFile::Missing),
        PathRead::Directory { .. } => "is a directory",
        PathRead::File(data) => match data.kind {
            files::EntryKind::Conflict => "is conflicted, so it is not read",
            files::EntryKind::Symlink => "is a symbolic link, which is not followed",
            files::EntryKind::Submodule | files::EntryKind::Directory => "is not a file",
            files::EntryKind::File if data.truncated => "is larger than 1 MiB, so it is not read",
            files::EntryKind::File => match files::text(&data.bytes, false) {
                Some(text) => return Ok(FlakeFile::Text(text.to_owned())),
                None => "is binary, not UTF-8 text",
            },
        },
    };
    problems.push(format!("{name} {problem}"));
    Ok(FlakeFile::Unreadable)
}

/// The flake of the one commit `rev` (default [`DEFAULT_FILES_REV`]) names; `None` when its root
/// directory has neither `flake.nix` nor `flake.lock`. Both files are parsed as a job of the
/// project, within its revset timeout, off the async workers.
pub async fn flake(
    state: &AppState,
    path: &ProjectPath,
    rev: Option<&str>,
) -> ApiResult<Option<FlakeView>> {
    let rev = rev
        .filter(|rev| !rev.trim().is_empty())
        .unwrap_or(DEFAULT_FILES_REV);
    let memoized = Memoized::of(state, path).await?;
    memoized
        .read("flake", &(rev,), async {
            let snapshot = state.registry.snapshot(path, None).await?;
            let id = snapshot.resolve(rev).await?;
            let mut problems = Vec::new();
            let nix_file = flake_file(&snapshot, &id, "flake.nix", &mut problems).await?;
            let lock_file = flake_file(&snapshot, &id, "flake.lock", &mut problems).await?;
            if matches!(
                (&nix_file, &lock_file),
                (FlakeFile::Missing, FlakeFile::Missing)
            ) {
                return Ok(None);
            }
            if matches!(nix_file, FlakeFile::Missing) {
                problems.push("flake.lock has no flake.nix beside it".to_owned());
            }
            let text = |file: FlakeFile| match file {
                FlakeFile::Text(text) => Some(text),
                FlakeFile::Missing | FlakeFile::Unreadable => None,
            };
            let (nix_text, lock_text) = (text(nix_file), text(lock_file));
            let project = state.registry.get(path).await?;
            let timeout = project.limits().revset_timeout;
            let (nix, lock, found) =
                crate::server::repo::job::run(&project, Some(timeout), move || {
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
                    Ok::<_, ApiError>((nix, lock, found))
                })
                .await?;
            problems.extend(found);
            let info = snapshot.commit(&id).await?;
            Ok::<_, ApiError>(Some(FlakeView {
                op_seq: op_seq(snapshot.op_seq()),
                rev: rev.to_owned(),
                commit: CommitSummary::from(&info),
                nix,
                lock,
                problems,
            }))
        })
        .await
}

/// The error of a read RPC: the message (internal for a server error), status, and code of an
/// API error. Treat's codes are kebab-case, so `bad_revset` is `bad-revset`.
pub(crate) fn rpc_error(err: ApiError) -> treat::Error {
    let error = if err.status.is_server_error() {
        tracing::error!(code = err.code, "{}", err.message);
        treat::Error::internal(err.message)
    } else {
        treat::Error::public(err.message)
    };
    let error = error.with_status(treat::FailureStatus::new(err.status.as_u16()));
    match RPC_CODES.iter().find(|(code, _)| *code == err.code) {
        Some((_, code)) => error.with_code(*code),
        None => error,
    }
}

/// The Treat error codes of the API error codes that reads return.
const RPC_CODES: [(&str, treat::ErrorCode); 22] = [
    (
        "ambiguous_revision",
        treat::ErrorCode::new("ambiguous-revision"),
    ),
    ("bad_commit_id", treat::ErrorCode::new("bad-commit-id")),
    ("bad_limit", treat::ErrorCode::new("bad-limit")),
    ("bad_parameter", treat::ErrorCode::new("bad-parameter")),
    ("bad_path", treat::ErrorCode::new("bad-path")),
    (
        "bad_project_path",
        treat::ErrorCode::new("bad-project-path"),
    ),
    ("bad_revset", treat::ErrorCode::new("bad-revset")),
    (
        "conflict_too_large",
        treat::ErrorCode::new("conflict-too-large"),
    ),
    ("conflicted_ref", treat::ErrorCode::new("conflicted-ref")),
    (
        "divergent_change",
        treat::ErrorCode::new("divergent-change"),
    ),
    ("internal", treat::ErrorCode::new("internal")),
    ("is_directory", treat::ErrorCode::new("is-directory")),
    ("no_flake", treat::ErrorCode::new("no-flake")),
    ("not_found", treat::ErrorCode::new("not-found")),
    (
        "object_not_found",
        treat::ErrorCode::new("object-not-found"),
    ),
    (
        "operation_not_found",
        treat::ErrorCode::new("operation-not-found"),
    ),
    (
        "path_not_conflicted",
        treat::ErrorCode::new("path-not-conflicted"),
    ),
    ("path_not_found", treat::ErrorCode::new("path-not-found")),
    (
        "project_not_found",
        treat::ErrorCode::new("project-not-found"),
    ),
    (
        "revision_not_found",
        treat::ErrorCode::new("revision-not-found"),
    ),
    ("timeout", treat::ErrorCode::new("timeout")),
    (
        "too_many_revisions",
        treat::ErrorCode::new("too-many-revisions"),
    ),
];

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
    dev_read_delay().await;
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

/// One page of the commits of `revset` (default: every visible commit) in the project at `path`
/// that change the path `file` or a path below it (`""` for every path), after the first
/// `offset`, as `jj log -r REVSET FILE` lists them. `count` is the size of that narrowed log
/// when it is cheap to count.
#[treat::rpc]
pub async fn file_log(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    revset: Option<String>,
    file: String,
    offset: Option<i64>,
    limit: Option<i64>,
) -> treat::Result<LogPage> {
    dev_read_delay().await;
    async {
        let offset = count(offset, "offset")?.unwrap_or(0);
        let limit = count(limit, "limit")?;
        path_log(
            state,
            &project_path(&path)?,
            revset.as_deref(),
            &file,
            offset,
            limit,
        )
        .await
    }
    .await
    .map_err(rpc_error)
}

/// The declarations (functions, types, modules, constants…) of the file `file` of the one commit
/// `rev` names in the project at `path`, in file order with 1-based line numbers. A line matcher
/// for Rust, TypeScript, JavaScript, Python and Go reads them, not a parser; other files, and
/// binary, conflicted or large ones, have none (`unavailable` says why).
#[treat::rpc]
pub async fn file_symbols(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
    file: String,
) -> treat::Result<FileSymbols> {
    async { file_symbols_at(state, &project_path(&path)?, &rev, &file).await }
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

/// The path `file` (`""` for the root) of the revision `rev` (default: the default bookmark) in
/// the project at `path`: a directory's entries or a file. Browsers call it too: the Code page's
/// file tree reads a directory when it is opened.
#[treat::rpc(browser)]
pub async fn browse_files(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: Option<String>,
    file: String,
) -> treat::Result<PathView> {
    dev_read_delay().await;
    async { browse(state, &project_path(&path)?, rev.as_deref(), &file).await }
        .await
        .map_err(rpc_error)
}

/// The README of the default bookmark of the project at `path`, if it has a text one.
#[treat::rpc]
pub async fn project_readme(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
) -> treat::Result<Option<ReadmeView>> {
    dev_read_delay().await;
    async { readme(state, &project_path(&path)?).await }
        .await
        .map_err(rpc_error)
}

/// The changes of the one commit `rev` names in the project at `path`, against the merge of its
/// parents, as `jj diff -r` shows them.
#[treat::rpc]
pub async fn revision_diff(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
) -> treat::Result<DiffView> {
    async { diff(state, &project_path(&path)?, &rev).await }
        .await
        .map_err(rpc_error)
}

/// The changes from `from` to `to` in the project at `path`, as `jj diff --from --to` shows
/// them.
#[treat::rpc]
pub async fn compare_revisions(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    from: String,
    to: String,
) -> treat::Result<DiffView> {
    async { compare(state, &project_path(&path)?, &from, &to).await }
        .await
        .map_err(rpc_error)
}

/// The conflicted paths of the one commit `rev` names in the project at `path`, with the kind of
/// each conflict.
#[treat::rpc]
pub async fn commit_conflicts(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
) -> treat::Result<CommitConflicts> {
    async { conflicts(state, &project_path(&path)?, &rev).await }
        .await
        .map_err(rpc_error)
}

/// The conflict at `file` of the one commit `rev` names in the project at `path`: its kind and
/// its content as resolved and conflicted regions.
#[treat::rpc]
pub async fn conflict_file(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: String,
    file: String,
) -> treat::Result<ConflictDetail> {
    async { conflict(state, &project_path(&path)?, &rev, &file).await }
        .await
        .map_err(rpc_error)
}

/// The flake of the one commit `rev` names (default: the default bookmark) in the project at
/// `path`: `flake.lock`'s input graph and the literal parts of `flake.nix`, without evaluating
/// anything. `None` when the commit has neither file.
#[treat::rpc]
pub async fn flake_info(
    state: &AppState,
    _signed_in: treat::extract::Extract<SignedIn>,
    path: String,
    rev: Option<String>,
) -> treat::Result<Option<FlakeView>> {
    dev_read_delay().await;
    async { flake(state, &project_path(&path)?, rev.as_deref()).await }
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

#[cfg(test)]
mod tests {
    use treat::axum::http::StatusCode;

    use super::RPC_CODES;
    use super::rpc_error;
    use crate::server::error::ApiError;

    #[test]
    fn rpc_errors_keep_their_codes_in_kebab_case() {
        let err = rpc_error(ApiError::bad_request("bad_revset", "invalid revset"));
        assert_eq!(err.code().map(|code| code.as_str()), Some("bad-revset"));
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        let err = rpc_error(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timeout",
            "timed out",
        ));
        assert_eq!(err.code().map(|code| code.as_str()), Some("timeout"));
        assert_eq!(err.status(), StatusCode::SERVICE_UNAVAILABLE);
        for (code, kebab) in RPC_CODES {
            assert_eq!(code.replace('_', "-"), kebab.as_str());
        }
    }
}
