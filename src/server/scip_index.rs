//! Code intelligence of a project's files, from SCIP indices (`agent-docs/nix-forge-plan.md` §8).
//!
//! A trunk job makes the indices of its commit ([`plan_builds`]): the outputs `scip.<system>.<name>`
//! of the flake, or else what an indexer in the default dev shell makes. [`ingest`] merges them into
//! the files of [`scip_store`] under [`ProjectFiles::ScipIndices`]; SQLite only knows which commits
//! have an index and which project owns the name of a package.
//!
//! A commit without an index uses the one of its nearest indexed ancestor, and its positions follow
//! the lines that did not change since; the others are left out ([`Moved`]). A symbol that the
//! project does not define is looked up in the Shelter projects that the commit pins, at the pinned
//! commits. Whatever leaves this module is of projects that the viewer may read, and only of commits
//! whose CI output they may see ([`ci_shelter_pins::may_see_ci_output`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;

use anyhow::Context as _;
use bstr::ByteSlice as _;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::diff::{ContentDiff, DiffHunkKind};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _,
    FromQueryResult, QueryFilter as _,
};
use shelter_proto::runner::ScipBuild;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_automation::FlakeOutput;
use crate::server::ci_runners;
use crate::server::ci_shelter_pins;
use crate::server::entities::project;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project_data::ProjectFiles;
use crate::server::projects::{can_maintain, write_txn};
use crate::server::query::statement;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::repo::lines::Work;
use crate::server::repo::snapshot::Snapshot;
use crate::server::scip_store::{self, Columns, FileIndex, Location, Span, Symbol, Written};
use crate::server::storage::{ProjectId as StorageProjectId, now_millis};
use crate::server::typeid::{ProjectId, UserId};

/// The outputs that one job builds as indices.
const MAX_BUILDS: usize = 16;
/// The commits of a project that keep an index, and the bytes they may take together.
const MAX_INDEXED_COMMITS: usize = 64;
const MAX_PROJECT_BYTES: i64 = 2 << 30;
/// The largest file whose positions are carried to another commit.
const MAX_TEXT_BYTES: usize = 2 << 20;
/// The files of one answer whose positions are carried to another commit.
const MAX_MOVED_FILES: usize = 32;
/// The files of one answer that are read to convert the columns of links into them.
const MAX_CONVERTED_FILES: usize = 128;
/// The pinned projects that a lookup considers.
const MAX_PINS: usize = 64;

/// One merge of indices at a time: it writes hundreds of megabytes, and what lies in the directory
/// of its project without a row is left over from one that failed.
static INGESTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipFileSymbol {
    pub symbol: String,
    pub display_name: String,
}

/// An occurrence of a symbol. Lines and columns count from 0, columns in UTF-16 units.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipOccurrenceView {
    /// The index in [`ScipFileView::symbols`].
    pub symbol: u32,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub is_definition: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipFileView {
    pub commit_id: String,
    /// The nearest indexed ancestor, when the commit has no index of its own. Its positions are
    /// those of this commit; lines that changed since then have none.
    pub inherited_from_commit: Option<String>,
    pub relative_path: String,
    pub symbols: Vec<ScipFileSymbol>,
    pub occurrences: Vec<ScipOccurrenceView>,
    /// Whether the file has more occurrences than are listed.
    pub truncated: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipLocationLink {
    pub project_path: String,
    /// The commit whose file has the position.
    pub commit_id: String,
    pub relative_path: String,
    pub start_line: i32,
    pub start_col: i32,
    pub end_line: i32,
    pub end_col: i32,
    pub cross_project: bool,
    /// Whether the lock file of the asking commit pins that project.
    pub pinned: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipSymbolView {
    pub symbol: String,
    pub display_name: String,
    /// Markdown.
    pub documentation: Option<String>,
    pub definitions: Vec<ScipLocationLink>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipReferences {
    pub references: Vec<ScipLocationLink>,
    /// Whether there are more than are listed.
    pub truncated: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipPackageMappingView {
    pub manager: String,
    pub package_name: String,
    /// `None` for a project that the viewer can't read.
    pub target_project_path: Option<String>,
    pub is_override: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipProjectStatusView {
    pub latest_commit_id: Option<String>,
    pub indexed_at: Option<DateTime<Utc>>,
    pub file_count: i64,
    pub symbol_count: i64,
    pub source: Option<String>,
    pub status: Option<String>,
    /// Why the newest trunk commit has no index, or not all of them.
    pub message: Option<String>,
    pub package_mappings: Vec<ScipPackageMappingView>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScipSymbolSearchMatch {
    pub symbol: String,
    pub display_name: String,
    pub relative_path: String,
    /// From 1, as in the `#L{line}` of code links.
    pub line: i32,
    pub commit_id: String,
}

/// Creates the tables of the indices. Older servers could not make an index, so of their rows only
/// the overrides count.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    let known = async |table: &str, column: &str| {
        db.query_one_raw(statement(
            "SELECT 1 FROM pragma_table_info(?) WHERE name = ?",
            [table.into(), column.into()],
        ))
        .await
        .map(|row| row.is_some())
    };
    // The systems of a commit used to share a row. The next trunk build makes its index again.
    if !known("shelter_scip_commits", "system").await? {
        db.execute_unprepared("DROP TABLE IF EXISTS shelter_scip_commits")
            .await?;
    }
    for sql in [
        // Each system that builds a commit has an index of its own, as its code can differ.
        "CREATE TABLE IF NOT EXISTS shelter_scip_commits (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             system TEXT NOT NULL,
             indexed_at INTEGER NOT NULL,
             file_count INTEGER NOT NULL DEFAULT 0,
             symbol_count INTEGER NOT NULL DEFAULT 0,
             source TEXT NOT NULL DEFAULT 'flake_output',
             status TEXT NOT NULL DEFAULT 'indexed',
             message TEXT,
             dir TEXT,
             size_bytes INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (project_id, commit_id, system)
         ) WITHOUT ROWID",
        "CREATE TABLE IF NOT EXISTS shelter_scip_packages (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             manager TEXT NOT NULL,
             package_name TEXT NOT NULL,
             target_project_path TEXT NOT NULL,
             is_override INTEGER NOT NULL DEFAULT 0,
             target_project_id TEXT REFERENCES projects (id) ON DELETE CASCADE,
             PRIMARY KEY (project_id, manager, package_name)
         ) WITHOUT ROWID",
        // The project that the name of a package stands for, where no pin or override decides:
        // the first one with an index that defines it.
        "CREATE TABLE IF NOT EXISTS shelter_scip_owners (
             manager TEXT NOT NULL,
             package_name TEXT NOT NULL,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             PRIMARY KEY (manager, package_name)
         ) WITHOUT ROWID",
        "CREATE INDEX IF NOT EXISTS shelter_scip_owners_project
         ON shelter_scip_owners (project_id)",
    ] {
        db.execute_raw(statement(sql, [])).await?;
    }
    if !known("shelter_scip_packages", "target_project_id").await? {
        db.execute_unprepared(
            "ALTER TABLE shelter_scip_packages
             ADD COLUMN target_project_id TEXT REFERENCES projects (id) ON DELETE CASCADE",
        )
        .await?;
    }
    for sql in [
        "DELETE FROM shelter_scip_packages WHERE is_override = 0",
        "UPDATE shelter_scip_packages SET target_project_id =
             (SELECT id FROM projects WHERE path = target_project_path)
         WHERE target_project_id IS NULL",
        "DROP INDEX IF EXISTS shelter_scip_pkg_lookup",
    ] {
        db.execute_raw(statement(sql, [])).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Making an index
// ---------------------------------------------------------------------------------------------

/// How a job tried to make one index: the file, or why there is none.
pub(crate) struct ScipResult {
    pub build: ScipBuild,
    pub index: Result<PathBuf, String>,
}

/// The indices to make of the trunk commit `commit` on `system`: all of its flake's `scip` outputs,
/// or, for a flake without any on any system, what the indexers of its languages make.
pub(crate) async fn plan_builds(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    system: &str,
    outputs: &[FlakeOutput],
) -> Vec<ScipBuild> {
    let of_system = |kind: &'static str| {
        outputs
            .iter()
            .filter(move |output| output.kind == kind && output.system.as_deref() == Some(system))
    };
    if of_system("scip").next().is_some() {
        let mut names = HashSet::new();
        let builds: Vec<ScipBuild> = of_system("scip")
            .filter_map(|output| {
                Some(ScipBuild {
                    name: build_name(&output.name, &mut names),
                    derivation: output.derivation.clone()?,
                    indexer: None,
                })
            })
            .take(MAX_BUILDS)
            .collect();
        if builds.is_empty() {
            let errors: Vec<_> = of_system("scip")
                .filter_map(|output| output.error.as_deref())
                .collect();
            record_failure(state, project, commit, system, "scip", &errors.join("\n")).await;
        }
        return builds;
    }
    let mut others: Vec<&str> = outputs
        .iter()
        .filter(|output| output.kind == "scip")
        .filter_map(|output| output.system.as_deref())
        .collect();
    if !others.is_empty() {
        others.sort_unstable();
        others.dedup();
        // The flake says what its index is, and the job of that system makes it, if there is one.
        match ci_runners::check_systems(&state.db, project, state.ci.is_some()).await {
            Ok(built) if !others.iter().any(|other| built.iter().any(|s| s == other)) => {
                let message = format!(
                    "The flake has scip outputs for {} only, and no runner builds for that",
                    others.join(", ")
                );
                record_failure(state, project, commit, system, "scip", &message).await;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(project = project.as_str(), %error, "could not list the systems of the runners");
            }
        }
        return Vec::new();
    }
    let shell = of_system("devShells")
        .find(|output| output.name == "default")
        .and_then(|output| output.derivation.clone());
    let Some(shell) = shell else {
        return Vec::new();
    };
    let snapshot = match state.registry.snapshot_by_id(storage_id(project)).await {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::warn!(project = project.as_str(), %error, "could not look for languages to index");
            return Vec::new();
        }
    };
    let mut builds = Vec::new();
    for (file, indexer) in [
        ("Cargo.toml", "rust-analyzer"),
        ("package.json", "scip-typescript"),
    ] {
        if let Ok(Some(_)) = read_text(&snapshot, commit, file).await {
            builds.push(ScipBuild {
                name: indexer.to_owned(),
                derivation: shell.clone(),
                indexer: Some(indexer.to_owned()),
            });
        }
    }
    builds
}

/// The name of a flake output as a file name that none of `names` is.
fn build_name(name: &str, names: &mut HashSet<String>) -> String {
    let plain: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "_-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(56)
        .collect();
    let mut unique = plain.clone();
    let mut n = 1;
    while !names.insert(unique.clone()) {
        n += 1;
        unique = format!("{plain}-{n}");
    }
    unique
}

/// Makes the index of `commit` on `system` from what a job built, in place of an earlier one. Gives
/// lines for the log of the job, which an index that could not be made does not fail.
pub(crate) async fn ingest(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    system: &str,
    results: Vec<ScipResult>,
) -> String {
    let (mut files, mut names, mut problems) = (Vec::new(), Vec::new(), Vec::new());
    for ScipResult { build, index } in results {
        let name = match &build.indexer {
            Some(indexer) => format!("{indexer} ({system})"),
            None => format!("scip.{system}.{}", build.name),
        };
        match index {
            Ok(file) => files.push(file),
            Err(problem) => problems.push(format!("{name}: {}", problem.trim())),
        }
        names.push(name);
    }
    let source = names.join(", ");
    let made = if files.is_empty() {
        None
    } else {
        match store(state, project, commit, system, &source, files, &problems).await {
            Ok(written) => Some(written),
            Err(error) => {
                problems.push(format!("{error:#}"));
                None
            }
        }
    };
    let mut log = String::new();
    match &made {
        Some(written) => {
            log.push_str(&format!(
                "\nCode intelligence: indexed {} files with {} definitions.\n",
                written.files, written.definitions
            ));
        }
        None => {
            record_failure(
                state,
                project,
                commit,
                system,
                &source,
                &problems.join("\n"),
            )
            .await;
        }
    }
    for problem in problems {
        log.push_str(&format!("\nCode intelligence: no index from {problem}\n"));
    }
    log
}

/// Writes and records the index that `files` are for `commit` on `system`.
async fn store(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    system: &str,
    source: &str,
    files: Vec<PathBuf>,
    problems: &[String],
) -> anyhow::Result<Written> {
    let _ingesting = INGESTING.lock().await;
    let root = ProjectFiles::ScipIndices.dir(&state.data_dir, project);
    let known: HashSet<String> = indexed_commits(&state.db, project)
        .await?
        .into_iter()
        .map(|row| row.dir)
        .collect();
    let name = format!("{commit}-{:08x}", rand_suffix()?);
    let dir = root.join(&name);
    let write = {
        let (root, dir) = (root.clone(), dir.clone());
        tokio::task::spawn_blocking(move || {
            remove_unknown(&root, &known)?;
            scip_store::write(&dir, &files).inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&dir);
            })
        })
    };
    let written = write.await??;
    let row = record(
        state, project, commit, system, source, &name, &written, problems,
    )
    .await;
    // What the change of the rows left without one: this index if it failed, or replaced ones.
    let known: HashSet<String> = indexed_commits(&state.db, project)
        .await?
        .into_iter()
        .map(|row| row.dir)
        .collect();
    tokio::task::spawn_blocking(move || remove_unknown(&root, &known)).await??;
    row.context("could not record the index")?;
    Ok(written)
}

fn rand_suffix() -> anyhow::Result<u32> {
    let mut bytes = [0; 4];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no random number: {error}"))?;
    Ok(u32::from_le_bytes(bytes))
}

/// Deletes the indices in `root` that `known` does not name.
fn remove_unknown(root: &std::path::Path, known: &HashSet<String>) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(root) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        if !known.contains(entry.file_name().to_string_lossy().as_ref()) {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

/// Records the index `dir` of `commit` on `system`, lets go of the oldest ones over the project's limits, and
/// gives the project the packages it defines that no other one has.
#[allow(clippy::too_many_arguments)]
async fn record(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    system: &str,
    source: &str,
    dir: &str,
    written: &Written,
    problems: &[String],
) -> Result<(), DbErr> {
    let id = project.as_str();
    let txn = write_txn(state).await?;
    let message = (!problems.is_empty()).then(|| problems.join("\n"));
    txn.execute_raw(statement(
        "INSERT INTO shelter_scip_commits
             (project_id, commit_id, system, indexed_at, file_count, symbol_count, source, status,
              message, dir, size_bytes)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'indexed', ?, ?, ?)
         ON CONFLICT (project_id, commit_id, system) DO UPDATE SET
             indexed_at = excluded.indexed_at,
             file_count = excluded.file_count,
             symbol_count = excluded.symbol_count,
             source = excluded.source,
             status = excluded.status,
             message = excluded.message,
             dir = excluded.dir,
             size_bytes = excluded.size_bytes",
        [
            id.into(),
            commit.into(),
            system.into(),
            now_millis().into(),
            (written.files as i64).into(),
            (written.definitions as i64).into(),
            source.into(),
            message.into(),
            dir.into(),
            (written.bytes as i64).into(),
        ],
    ))
    .await?;
    // Each commit with its size, the last indexed first.
    let mut commits: Vec<(String, i64)> = Vec::new();
    for row in indexed_commits(&txn, project).await? {
        match commits.iter_mut().find(|(id, _)| *id == row.commit_id) {
            Some((_, size)) => *size += row.size_bytes,
            None => commits.push((row.commit_id, row.size_bytes)),
        }
    }
    let mut total = 0;
    for (n, (old, size)) in commits.into_iter().enumerate() {
        total += size;
        if n > 0 && (n >= MAX_INDEXED_COMMITS || total > MAX_PROJECT_BYTES) {
            txn.execute_raw(statement(
                "DELETE FROM shelter_scip_commits WHERE project_id = ? AND commit_id = ?",
                [id.into(), old.into()],
            ))
            .await?;
        }
    }
    // The packages of a commit are those of all its systems.
    txn.execute_raw(statement(
        "DELETE FROM shelter_scip_owners WHERE project_id = ?1 AND NOT EXISTS (
             SELECT 1 FROM shelter_scip_commits
             WHERE project_id = ?1 AND commit_id = ?2 AND system <> ?3 AND status = 'indexed')",
        [id.into(), commit.into(), system.into()],
    ))
    .await?;
    for (manager, package) in &written.packages {
        txn.execute_raw(statement(
            "INSERT INTO shelter_scip_owners (manager, package_name, project_id)
             VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            [manager.as_str().into(), package.as_str().into(), id.into()],
        ))
        .await?;
    }
    txn.commit().await
}

/// Records why `commit` has no index of `system`, unless another job made one.
async fn record_failure(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    system: &str,
    source: &str,
    message: &str,
) {
    let recorded = state
        .db
        .execute_raw(statement(
            "INSERT INTO shelter_scip_commits
                 (project_id, commit_id, system, indexed_at, source, status, message)
             VALUES (?, ?, ?, ?, ?, 'failed', ?)
             ON CONFLICT (project_id, commit_id, system) DO UPDATE SET
                 indexed_at = excluded.indexed_at,
                 source = excluded.source,
                 message = excluded.message
             WHERE shelter_scip_commits.status = 'failed'",
            [
                project.as_str().into(),
                commit.into(),
                system.into(),
                now_millis().into(),
                source.into(),
                message.into(),
            ],
        ))
        .await;
    if let Err(error) = recorded {
        tracing::warn!(project = project.as_str(), commit, %error, "could not record a failed index");
    }
}

// ---------------------------------------------------------------------------------------------
// Finding an index
// ---------------------------------------------------------------------------------------------

#[derive(FromQueryResult)]
struct IndexedCommit {
    commit_id: String,
    system: String,
    /// Whether the job could make all of its indices.
    complete: bool,
    file_count: i64,
    dir: String,
    size_bytes: i64,
}

/// The indices of `project`, the last made first.
async fn indexed_commits(
    db: &impl sea_orm::ConnectionTrait,
    project: &ProjectId,
) -> Result<Vec<IndexedCommit>, DbErr> {
    IndexedCommit::find_by_statement(statement(
        "SELECT commit_id, system, message IS NULL AS complete, file_count, dir, size_bytes
         FROM shelter_scip_commits
         WHERE project_id = ? AND status = 'indexed'
         ORDER BY indexed_at DESC, commit_id, system",
        [project.as_str().into()],
    ))
    .all(db)
    .await
}

/// The indices of a commit that the viewer may read, which answer together.
struct Index {
    snapshot: Snapshot,
    /// The commit that the index was asked for.
    commit: String,
    /// The commit that it is of: this one, or its nearest indexed ancestor.
    source: String,
    /// One of each system: complete ones first, then those of more files.
    dirs: Vec<PathBuf>,
}

impl Index {
    fn inherited(&self) -> bool {
        self.commit != self.source
    }
}

fn storage_id(project: &ProjectId) -> StorageProjectId {
    StorageProjectId::new(*project.uuid().as_bytes())
}

/// The index for the commit `rev` of `project`, if there is one and `viewer` may see it.
async fn index_at(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    rev: &str,
) -> ApiResult<Option<Index>> {
    let indexed = indexed_commits(&state.db, &project.id).await?;
    if indexed.is_empty() {
        return Ok(None);
    }
    let snapshot = state
        .registry
        .snapshot_by_id(storage_id(&project.id))
        .await?;
    let commit = snapshot.resolve(rev).await?.hex();
    let mut source = indexed.iter().find(|row| row.commit_id == commit);
    if source.is_none() {
        let any = indexed
            .iter()
            .map(|row| format!("commit_id({})", row.commit_id))
            .collect::<Vec<_>>()
            .join(" | ");
        let nearest = format!("heads(::commit_id({commit}) & ({any}))");
        let nearest = snapshot.evaluate(&nearest, 0, 1).await?.items.pop();
        source = nearest.and_then(|found| {
            let id = found.id.hex();
            indexed.iter().find(|row| row.commit_id == id)
        });
    }
    let Some(source) = source.map(|row| row.commit_id.clone()) else {
        return Ok(None);
    };
    if !ci_shelter_pins::may_see_ci_output(state, Some(viewer), project, &source).await? {
        return Ok(None);
    }
    let mut systems: Vec<_> = indexed
        .into_iter()
        .filter(|row| row.commit_id == source)
        .collect();
    systems.sort_by(|a, b| {
        let rank = |row: &IndexedCommit| (!row.complete, -row.file_count);
        rank(a).cmp(&rank(b)).then_with(|| a.system.cmp(&b.system))
    });
    let root = ProjectFiles::ScipIndices.dir(&state.data_dir, &project.id);
    Ok(Some(Index {
        snapshot,
        commit,
        source,
        dirs: systems.into_iter().map(|row| root.join(row.dir)).collect(),
    }))
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(ApiError::internal)?
        .map_err(|error| ApiError::internal(format!("{error:#}")))
}

/// The regular file `path` of `commit`, unless it is too large.
async fn read_text(snapshot: &Snapshot, commit: &str, path: &str) -> ApiResult<Option<Bytes>> {
    let (Some(commit), Ok(path)) = (
        CommitId::try_from_hex(commit),
        RepoPathBuf::from_internal_string(path),
    ) else {
        return Ok(None);
    };
    Ok(
        match snapshot
            .read_path(&commit, &path, Some(MAX_TEXT_BYTES))
            .await?
        {
            PathRead::File(file)
                if file.kind == EntryKind::File && !file.truncated && !file.too_large =>
            {
                Some(file.bytes)
            }
            _ => None,
        },
    )
}

/// Where the lines of a file are at another commit.
enum Moved {
    /// The file is the same.
    Same,
    /// The unchanged lines, and where each run of them starts at the other commit.
    Runs(Vec<(Range<i32>, i32)>),
}

impl Moved {
    fn between(limits: &crate::server::project::Limits, from: &[u8], to: &[u8]) -> Self {
        if from == to {
            return Self::Same;
        }
        // Like the diffs of pages, nothing that takes jj too long.
        if Work::default().compare(limits, from, to).is_err() {
            return Self::Runs(Vec::new());
        }
        let count = |text: &[u8]| text.lines_with_terminator().count() as i32;
        let (mut from_line, mut to_line, mut runs) = (0, 0, Vec::new());
        for hunk in ContentDiff::by_line([from, to]).hunks() {
            let lines = count(hunk.contents[0]);
            if hunk.kind == DiffHunkKind::Matching {
                runs.push((from_line..from_line + lines, to_line));
            }
            from_line += lines;
            to_line += count(hunk.contents[1]);
        }
        Self::Runs(runs)
    }

    /// `span` at the other commit; `None` when a line of it changed.
    fn span(&self, span: Span) -> Option<Span> {
        let Self::Runs(runs) = self else {
            return Some(span);
        };
        let run = runs.partition_point(|(from, _)| from.end <= span.0);
        let (from, to) = runs.get(run)?;
        (from.contains(&span.0) && from.contains(&span.2)).then(|| {
            let by = to - from.start;
            Span(span.0 + by, span.1, span.2 + by, span.3)
        })
    }
}

/// The text of a file, and where its lines start.
struct Lines {
    text: Bytes,
    starts: Vec<usize>,
}

impl Lines {
    fn of(text: Bytes) -> Self {
        let ends = text.iter().enumerate().filter(|(_, byte)| **byte == b'\n');
        let starts = std::iter::once(0).chain(ends.map(|(at, _)| at + 1));
        Self {
            starts: starts.collect(),
            text,
        }
    }

    /// `span`, whose columns count `columns`, in UTF-16 units; `None` if the file has no such line.
    fn utf16(&self, span: Span, columns: Columns) -> Option<Span> {
        let column = |line: i32, at: i32| {
            let line = usize::try_from(line).ok()?;
            let start = *self.starts.get(line)?;
            if columns == Columns::Utf16 {
                return Some(at);
            }
            let end = self.starts.get(line + 1).copied();
            let line = &self.text[start..end.unwrap_or(self.text.len())];
            let line = String::from_utf8_lossy(line);
            Some(scip_store::utf16_column(&line, at, columns))
        };
        let Span(line, start, end_line, end) = span;
        Some(Span(
            line,
            column(line, start)?,
            end_line,
            column(end_line, end)?,
        ))
    }
}

impl Index {
    /// How the lines of `path` moved from the indexed commit to the asked one, and the file there;
    /// `None` when it is gone or too large.
    async fn moved(&self, path: &str) -> ApiResult<Option<(Moved, Bytes)>> {
        let Some(to) = read_text(&self.snapshot, &self.commit, path).await? else {
            return Ok(None);
        };
        if !self.inherited() {
            return Ok(Some((Moved::Same, to)));
        }
        let Some(from) = read_text(&self.snapshot, &self.source, path).await? else {
            return Ok(None);
        };
        let limits = self.snapshot.project().limits().clone();
        blocking(move || Ok(Some((Moved::between(&limits, &from, &to), to)))).await
    }

    /// The first index of the file `path`, with positions of the asked commit in UTF-16 columns.
    async fn file(&self, path: &str) -> ApiResult<Option<FileIndex>> {
        let (dirs, name) = (self.dirs.clone(), path.to_owned());
        let read = move || {
            for dir in dirs {
                if let Some(index) = scip_store::read_file(&dir, &name)? {
                    return Ok(Some(index));
                }
            }
            Ok(None)
        };
        let Some(mut index) = blocking(read).await? else {
            return Ok(None);
        };
        let Some((moved, text)) = self.moved(path).await? else {
            return Ok(None);
        };
        blocking(move || {
            let lines = Lines::of(text);
            let columns = index.columns;
            index.occurrences.retain_mut(|occurrence| {
                let span = moved.span(occurrence.span);
                let Some(span) = span.and_then(|span| lines.utf16(span, columns)) else {
                    return false;
                };
                occurrence.span = span;
                true
            });
            Ok(Some(index))
        })
        .await
    }

    /// `locations` of the index as links to the asked commit, or to the indexed one for a position
    /// that changed since.
    async fn links(
        &self,
        project_path: &str,
        locations: Vec<Location>,
        origin: Origin,
    ) -> ApiResult<Vec<ScipLocationLink>> {
        // The files at the asked commit, and at the indexed one.
        let mut files: HashMap<String, Option<(Moved, Lines)>> = HashMap::new();
        let mut sources: HashMap<String, Option<Lines>> = HashMap::new();
        let mut links = Vec::with_capacity(locations.len());
        for Location {
            path,
            span,
            columns,
        } in locations
        {
            if self.inherited() && !files.contains_key(&path) && files.len() < MAX_MOVED_FILES {
                let moved = self.moved(&path).await?;
                let moved = moved.map(|(moved, text)| (moved, Lines::of(text)));
                files.insert(path.clone(), moved);
            }
            let moved = files
                .get(&path)
                .and_then(Option::as_ref)
                .and_then(|(moved, lines)| lines.utf16(moved.span(span)?, columns));
            let (commit, Span(line, column, end_line, end_column)) = match moved {
                Some(span) => (&self.commit, span),
                None => {
                    if columns != Columns::Utf16
                        && !sources.contains_key(&path)
                        && sources.len() < MAX_CONVERTED_FILES
                    {
                        let text = read_text(&self.snapshot, &self.source, &path).await?;
                        sources.insert(path.clone(), text.map(Lines::of));
                    }
                    let lines = sources.get(&path).and_then(Option::as_ref);
                    let converted = lines.and_then(|lines| lines.utf16(span, columns));
                    (&self.source, converted.unwrap_or(span))
                }
            };
            links.push(ScipLocationLink {
                project_path: project_path.to_owned(),
                commit_id: commit.clone(),
                relative_path: path,
                start_line: line,
                start_col: column,
                end_line,
                end_col: end_column,
                cross_project: origin != Origin::Own,
                pinned: origin == Origin::Pinned,
            });
        }
        Ok(links)
    }

    async fn find(&self, symbol: &str, any_version: bool) -> ApiResult<scip_store::Found> {
        let (dirs, symbol) = (self.dirs.clone(), symbol.to_owned());
        blocking(move || {
            let mut all = scip_store::Found::default();
            for dir in dirs {
                all.merge(scip_store::find(&dir, &symbol, any_version)?);
            }
            Ok(all)
        })
        .await
    }
}

/// How a location's project relates to the one that asks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Own,
    Pinned,
    Latest,
}

// ---------------------------------------------------------------------------------------------
// Lookups
// ---------------------------------------------------------------------------------------------

/// The symbols in the file `path` at `commit`; `None` without an index that `viewer` may see.
pub(crate) async fn read_file_occurrences(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    commit: &str,
    path: &str,
) -> ApiResult<Option<ScipFileView>> {
    let Some(index) = index_at(state, viewer, project, commit).await? else {
        return Ok(None);
    };
    let file = index.file(path).await?.unwrap_or_default();
    Ok(Some(ScipFileView {
        inherited_from_commit: index.inherited().then_some(index.source),
        commit_id: index.commit,
        relative_path: path.to_owned(),
        symbols: file
            .symbols
            .into_iter()
            .map(|symbol| ScipFileSymbol {
                display_name: symbol
                    .name
                    .unwrap_or_else(|| scip_store::display_name(&symbol.symbol)),
                symbol: symbol.symbol,
            })
            .collect(),
        occurrences: file
            .occurrences
            .into_iter()
            .map(|occurrence| {
                let Span(start_line, start_col, end_line, end_col) = occurrence.span;
                ScipOccurrenceView {
                    symbol: occurrence.symbol,
                    start_line,
                    start_col,
                    end_line,
                    end_col,
                    is_definition: occurrence.definition,
                }
            })
            .collect(),
        truncated: file.truncated,
    }))
}

/// What the index knows about the `local` symbol `symbol` of the file `path`, whose positions are
/// those of the asked commit.
async fn local(index: &Index, path: Option<&str>, symbol: &str) -> ApiResult<scip_store::Found> {
    let path = path.ok_or_else(|| {
        ApiError::bad_request(
            "missing_file",
            "a local symbol needs the path of the file that it is in",
        )
    })?;
    let mut found = scip_store::Found::default();
    let Some(file) = index.file(path).await? else {
        return Ok(found);
    };
    let Some(id) = file.symbols.iter().position(|entry| entry.symbol == symbol) else {
        return Ok(found);
    };
    found.documentation = file.symbols[id].documentation.clone();
    for occurrence in &file.occurrences {
        if occurrence.symbol as usize != id {
            continue;
        }
        let list = if occurrence.definition {
            &mut found.definitions
        } else {
            &mut found.references
        };
        if list.len() == scip_store::MAX_LOCATIONS {
            found.truncated = true;
            continue;
        }
        list.push(Location {
            path: path.to_owned(),
            span: occurrence.span,
            columns: Columns::Utf16,
        });
    }
    Ok(found)
}

/// Links to `locations`, which are positions of `index`'s asked commit already.
fn local_links(index: &Index, project: &str, locations: Vec<Location>) -> Vec<ScipLocationLink> {
    locations
        .into_iter()
        .map(|Location { path, span, .. }| ScipLocationLink {
            project_path: project.to_owned(),
            commit_id: index.commit.clone(),
            relative_path: path,
            start_line: span.0,
            start_col: span.1,
            end_line: span.2,
            end_col: span.3,
            cross_project: false,
            pinned: false,
        })
        .collect()
}

/// The documentation and the definitions of `symbol`, as `commit` of `project` uses it: in the
/// project itself, or else in a project that it depends on and `viewer` may read. `file` is the file
/// that the symbol is in; a `local` one needs it.
pub(crate) async fn resolve_symbol(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    commit: &str,
    symbol: &str,
    file: Option<&str>,
) -> ApiResult<ScipSymbolView> {
    let mut view = ScipSymbolView {
        symbol: symbol.to_owned(),
        display_name: scip_store::display_name(symbol),
        documentation: None,
        definitions: Vec::new(),
    };
    let index = index_at(state, viewer, project, commit).await?;
    if scip_store::is_local(symbol) {
        if let Some(index) = index {
            let found = local(&index, file, symbol).await?;
            view.documentation = found.documentation;
            view.definitions = local_links(&index, &project.path, found.definitions);
        }
        return Ok(view);
    }
    if let Some(index) = &index {
        let found = index.find(symbol, false).await?;
        view.documentation = found.documentation;
        view.definitions = index
            .links(&project.path, found.definitions, Origin::Own)
            .await?;
    }
    if view.definitions.is_empty()
        && let Some(parsed) = Symbol::parse(symbol)
    {
        // Without an index, the commit may still say what it pins.
        let commit = match index {
            Some(index) => index.commit,
            None => state
                .registry
                .snapshot_by_id(storage_id(&project.id))
                .await?
                .resolve(commit)
                .await?
                .hex(),
        };
        for (target, rev) in providers(state, viewer, project, &commit, &parsed).await? {
            let origin = if rev.is_some() {
                Origin::Pinned
            } else {
                Origin::Latest
            };
            let rev = rev.as_deref().unwrap_or("trunk()");
            let index = match index_at(state, viewer, &target, rev).await {
                Ok(Some(index)) => index,
                Ok(None) => continue,
                // A pin can name a commit that the project no longer has, or never had.
                Err(error) if error.status.is_client_error() => continue,
                Err(error) => return Err(error),
            };
            let found = index.find(symbol, true).await?;
            if found.definitions.is_empty() {
                continue;
            }
            view.documentation = found.documentation.or(view.documentation);
            view.definitions = index.links(&target.path, found.definitions, origin).await?;
            break;
        }
    }
    Ok(view)
}

/// The projects that may define the package of `symbol` for `commit` of `project`, and that
/// `viewer` may read, each at its pinned commit: the project that an override names, or the ones
/// that the commit pins, and then, if it is not pinned, the one that owns the package's name.
async fn providers(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    commit: &str,
    symbol: &Symbol,
) -> ApiResult<Vec<(project::Model, Option<String>)>> {
    let named =
        async |sql: &str, values: Vec<sea_orm::Value>| -> Result<Option<ProjectId>, DbErr> {
            let row = state.db.query_one_raw(statement(sql, values)).await?;
            row.map(|row| row.try_get_by_index(0)).transpose()
        };
    let (manager, package) = (symbol.manager.as_str(), symbol.package.as_str());
    let chosen = named(
        "SELECT target_project_id FROM shelter_scip_packages
         WHERE project_id = ? AND manager = ? AND package_name = ? AND is_override = 1
           AND target_project_id IS NOT NULL",
        vec![project.id.as_str().into(), manager.into(), package.into()],
    )
    .await?;
    let pins = ci_shelter_pins::usable_shelter_pins(state, &project.id, commit).await?;
    let mut revs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for pin in pins.iter().take(MAX_PINS) {
        let revs = revs.entry(&pin.project_path).or_default();
        if !revs.contains(&pin.rev.as_str()) {
            revs.push(&pin.rev);
        }
    }
    let pinned = project::Entity::find()
        .filter(project::Column::Path.is_in(revs.keys().copied()))
        .filter(project::Column::Id.ne(project.id.clone()))
        .filter(access::readable_by(viewer))
        .all(&state.db)
        .await?;
    let owner =
        match &chosen {
            Some(chosen) => Some(chosen.clone()),
            None => named(
                "SELECT project_id FROM shelter_scip_owners WHERE manager = ? AND package_name = ?",
                vec![manager.into(), package.into()],
            )
            .await?,
        };
    let mut found = Vec::new();
    // The owner first: two pinned projects can both have the package, such as a fork.
    let (owned, others): (Vec<_>, Vec<_>) = pinned
        .into_iter()
        .partition(|target| Some(&target.id) == owner.as_ref());
    let is_pinned = !owned.is_empty();
    for target in owned
        .into_iter()
        .chain(others.into_iter().filter(|_| chosen.is_none()))
    {
        for rev in &revs[target.path.as_str()] {
            found.push((target.clone(), Some((*rev).to_owned())));
        }
    }
    if let Some(owner) = owner
        && !is_pinned
        && owner != project.id
        && let Some(target) = project::Entity::find_by_id(owner)
            .filter(access::readable_by(viewer))
            .one(&state.db)
            .await?
    {
        found.push((target, None));
    }
    Ok(found)
}

/// Where `commit` of `project` uses `symbol`, other than to define it. `file` as in
/// [`resolve_symbol`].
pub(crate) async fn resolve_references(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    commit: &str,
    symbol: &str,
    file: Option<&str>,
) -> ApiResult<ScipReferences> {
    let mut answer = ScipReferences {
        references: Vec::new(),
        truncated: false,
    };
    let Some(index) = index_at(state, viewer, project, commit).await? else {
        return Ok(answer);
    };
    if scip_store::is_local(symbol) {
        let found = local(&index, file, symbol).await?;
        answer.references = local_links(&index, &project.path, found.references);
        answer.truncated = found.truncated;
    } else {
        let found = index.find(symbol, false).await?;
        answer.references = index
            .links(&project.path, found.references, Origin::Own)
            .await?;
        answer.truncated = found.truncated;
    }
    Ok(answer)
}

pub(crate) async fn project_status(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
) -> ApiResult<ScipProjectStatusView> {
    #[derive(FromQueryResult)]
    struct CommitRow {
        commit_id: String,
        indexed_at: i64,
        file_count: i64,
        symbol_count: i64,
        source: String,
        status: String,
        message: Option<String>,
    }
    // One row for each system of the newest commit.
    let newest = async |condition: &str| {
        CommitRow::find_by_statement(statement(
            format!(
                "SELECT commit_id, indexed_at, file_count, symbol_count, source, status, message
                 FROM shelter_scip_commits WHERE project_id = ?1 {condition} AND commit_id =
                     (SELECT commit_id FROM shelter_scip_commits WHERE project_id = ?1 {condition}
                      ORDER BY indexed_at DESC LIMIT 1)
                 ORDER BY file_count DESC, system"
            ),
            [project.id.as_str().into()],
        ))
        .all(&state.db)
        .await
    };
    // Why an index failed is output of a job, like its log.
    let rows = newest("").await?;
    let message = match rows.first() {
        None => Some("No trunk build has made an index yet.".to_owned()),
        Some(row) => {
            let messages: Vec<&str> = rows.iter().filter_map(|r| r.message.as_deref()).collect();
            let commit = &row.commit_id;
            let may_see = !messages.is_empty()
                && ci_shelter_pins::may_see_ci_output(state, Some(viewer), project, commit).await?;
            may_see.then(|| messages.join("\n"))
        }
    };

    #[derive(FromQueryResult)]
    struct PackageRow {
        manager: String,
        package_name: String,
        path: Option<String>,
        is_override: bool,
    }
    let packages = PackageRow::find_by_statement(statement(
        format!(
            "SELECT o.manager, o.package_name, p.path, 1 AS is_override
             FROM shelter_scip_packages o LEFT JOIN projects p ON p.id = o.target_project_id AND {}
             WHERE o.project_id = ? AND o.is_override = 1
             UNION ALL
             SELECT o.manager, o.package_name, p.path, 0
             FROM shelter_scip_owners o JOIN projects p ON p.id = o.project_id
             WHERE o.project_id = ?
             ORDER BY 1, 2, 4 DESC",
            access::readable_sql("p", "?")
        ),
        [
            viewer.as_str().into(),
            project.id.as_str().into(),
            project.id.as_str().into(),
        ],
    ))
    .all(&state.db)
    .await?;

    let mut view = ScipProjectStatusView {
        latest_commit_id: None,
        indexed_at: None,
        file_count: 0,
        symbol_count: 0,
        source: None,
        status: None,
        message,
        package_mappings: packages
            .into_iter()
            .map(|row| ScipPackageMappingView {
                manager: row.manager,
                package_name: row.package_name,
                target_project_path: row.path,
                is_override: row.is_override,
            })
            .collect(),
    };
    let rows = newest("AND status = 'indexed'").await?;
    if let Some(row) = rows.first() {
        // The systems mostly index the same files, so the counts are those of the largest index.
        view.latest_commit_id = Some(row.commit_id.clone());
        let indexed_at = rows.iter().map(|row| row.indexed_at).max();
        view.indexed_at = indexed_at.and_then(DateTime::from_timestamp_millis);
        view.file_count = row.file_count;
        view.symbol_count = row.symbol_count;
        let sources: Vec<&str> = rows.iter().map(|row| row.source.as_str()).collect();
        view.source = Some(sources.join(", "));
        view.status = Some(row.status.clone());
    }
    Ok(view)
}

/// The definitions on trunk whose names match `query`, best first.
pub(crate) async fn search_symbols(
    state: &AppState,
    viewer: &UserId,
    project: &project::Model,
    query: &str,
    limit: usize,
) -> ApiResult<Vec<ScipSymbolSearchMatch>> {
    let query = query.trim().trim_start_matches('#').to_owned();
    if query.chars().count() < 2 || query.len() > 256 {
        return Ok(Vec::new());
    }
    let index = match index_at(state, viewer, project, "trunk()").await {
        Ok(Some(index)) => index,
        Ok(None) => return Ok(Vec::new()),
        // An empty project has no trunk.
        Err(error) if error.status.is_client_error() => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let dirs = index.dirs.clone();
    let found = blocking(move || scip_store::search(&dirs, &query, limit.clamp(1, 25))).await?;
    Ok(found
        .into_iter()
        .map(|found| ScipSymbolSearchMatch {
            symbol: found.symbol,
            display_name: found.name,
            relative_path: found.path,
            line: found.line.saturating_add(1),
            commit_id: index.source.clone(),
        })
        .collect())
}

// ---------------------------------------------------------------------------------------------
// Calls of the browser
// ---------------------------------------------------------------------------------------------

async fn readable(state: &AppState, viewer: &SignedIn, path: &str) -> ApiResult<project::Model> {
    let path = access::project_path(state, &viewer.user().id, path).await?;
    access::readable(&state.db, &viewer.user().id, path.as_str()).await
}

/// Definitions on trunk whose names match `query`, for the `#symbol` search.
#[treat::rpc(browser)]
pub async fn scip_search_symbols(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    query: String,
    limit: Option<u64>,
) -> ApiResult<Vec<ScipSymbolSearchMatch>> {
    let project = readable(state, &viewer, &path).await?;
    let limit = limit.unwrap_or(12) as usize;
    search_symbols(state, &viewer.user().id, &project, &query, limit).await
}

/// The symbols of a file at `commit_id`.
#[treat::rpc(browser)]
pub async fn scip_file_occurrences(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    relative_path: String,
) -> ApiResult<Option<ScipFileView>> {
    let project = readable(state, &viewer, &path).await?;
    read_file_occurrences(
        state,
        &viewer.user().id,
        &project,
        &commit_id,
        &relative_path,
    )
    .await
}

/// The documentation and the definitions of a symbol in the file `relative_path`.
#[treat::rpc(browser)]
pub async fn scip_symbol(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    relative_path: String,
    symbol: String,
) -> ApiResult<ScipSymbolView> {
    let project = readable(state, &viewer, &path).await?;
    let file = Some(relative_path.as_str());
    resolve_symbol(
        state,
        &viewer.user().id,
        &project,
        &commit_id,
        &symbol,
        file,
    )
    .await
}

/// The uses of a symbol in the file `relative_path`, in the whole project.
#[treat::rpc(browser)]
pub async fn scip_references(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    relative_path: String,
    symbol: String,
) -> ApiResult<ScipReferences> {
    let project = readable(state, &viewer, &path).await?;
    let file = Some(relative_path.as_str());
    resolve_references(
        state,
        &viewer.user().id,
        &project,
        &commit_id,
        &symbol,
        file,
    )
    .await
}

/// Whether trunk has an index, and which projects packages stand for.
#[treat::rpc(browser)]
pub async fn scip_project_status(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ScipProjectStatusView> {
    let project = readable(state, &viewer, &path).await?;
    project_status(state, &viewer.user().id, &project).await
}

/// The project at `path`, whose package overrides `viewer` may change.
async fn overridable(
    state: &AppState,
    viewer: &Extract<SignedIn>,
    path: &str,
) -> ApiResult<project::Model> {
    let project = readable(state, viewer, path).await?;
    if !can_maintain(&state.db, &project.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can configure SCIP package overrides",
        ));
    }
    Ok(project)
}

/// Lets the pins and the owner of a package's name decide again what it stands for.
#[treat::rpc(browser)]
pub async fn remove_scip_package_override(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    manager: String,
    package_name: String,
) -> ApiResult<ScipProjectStatusView> {
    let project = overridable(state, &viewer, &path).await?;
    remove_override(state, &project.id, &manager, &package_name).await?;
    project_status(state, &viewer.user().id, &project).await
}

pub(crate) async fn remove_override(
    state: &AppState,
    project: &ProjectId,
    manager: &str,
    package: &str,
) -> Result<(), DbErr> {
    let sql = "DELETE FROM shelter_scip_packages
               WHERE project_id = ? AND manager = ? AND package_name = ?";
    let key = [project.as_str().into(), manager.into(), package.into()];
    state.db.execute_raw(statement(sql, key)).await?;
    Ok(())
}

/// Makes a package stand for a project in the definitions of this project's files.
#[treat::rpc(browser)]
pub async fn upsert_scip_package_override(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    manager: String,
    package_name: String,
    target_project_path: String,
) -> ApiResult<ScipProjectStatusView> {
    let project = overridable(state, &viewer, &path).await?;
    let (manager, package) = (manager.trim(), package_name.trim());
    if manager.is_empty() || package.is_empty() || manager.len() > 64 || package.len() > 256 {
        return Err(ApiError::bad_request(
            "bad_package",
            "A package needs a manager of at most 64 bytes and a name of at most 256",
        ));
    }
    let target = readable(state, &viewer, target_project_path.trim()).await?;
    state
        .db
        .execute_raw(statement(
            "INSERT INTO shelter_scip_packages
                 (project_id, manager, package_name, target_project_path, target_project_id,
                  is_override)
             VALUES (?, ?, ?, ?, ?, 1)
             ON CONFLICT (project_id, manager, package_name) DO UPDATE SET
                 target_project_path = excluded.target_project_path,
                 target_project_id = excluded.target_project_id,
                 is_override = 1",
            [
                project.id.as_str().into(),
                manager.into(),
                package.into(),
                target.path.as_str().into(),
                target.id.as_str().into(),
            ],
        ))
        .await?;
    project_status(state, &viewer.user().id, &project).await
}
