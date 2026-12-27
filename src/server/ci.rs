//! An advisory CI slot in shelter-server. Playpen runs each check in a disposable VM.

use super::ci_automation as automation;
pub(crate) use super::ci_automation::{queue_proposal, queue_trunk};
use super::ci_graph::{BuildGraph, BuildGraphDelta, BuildGraphHead};
use super::ci_options::{CiOptions, cache_project};
use super::ci_report::{CheckReport, CheckReportHead};

use std::collections::HashSet;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::repo::Repo as _;
use sea_orm::sea_query::StringLen;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects::read_project_header;
use crate::server::proposals::rows;
use crate::server::query::statement;
use crate::server::repo::archive::commit_mtime;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::job;
use crate::server::storage::ProjectId as StorageProjectId;
use crate::server::subprojects::is_wiki;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) use super::ci_guest as guest;

const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SOURCE_BYTES: usize = 64 << 20;
const MAX_SOURCE_ENTRIES: usize = 20_000;
pub(super) const MAX_LOG_BYTES: usize = 64 << 10;
/// The log of a job for a commit without a flake or Tack entrypoint.
pub(super) const NO_FLAKE: &str = "No flake.nix or Tack entrypoint (.tack/pins.toml with ci.nix or default.nix) at this revision; no packages or checks to run.";
/// The line that starts a log whose beginning was dropped.
pub(super) const TRUNCATED: &str = "[Earlier output truncated]\n";

pub(crate) struct Runner {
    pub(super) machine: guest::Machine,
    pub(super) slot: Arc<tokio::sync::Semaphore>,
    live: parking_lot::Mutex<Option<LiveCheck>>,
}

impl Runner {
    pub(crate) fn open(
        vmm: &Path,
        image: &Path,
        state_dir: &Path,
        options: &CiOptions,
    ) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            machine: guest::Machine::open(vmm, image, state_dir, options)?,
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
            live: parking_lot::Mutex::new(None),
        }))
    }
}

/// What a job may do with the build cache of its project.
#[derive(Clone, Copy)]
pub(crate) enum CacheAccess {
    Read,
    /// Also saves what the job builds. Only for commits of the default bookmark.
    ReadWrite,
}

/// Sandbox CI needs Playpen, which runs only on x86_64 or aarch64 Linux. Elsewhere no
/// [`guest::Machine`] opens, so no [`Runner`] exists and nothing here can be reached.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(super) mod guest {
    use std::collections::HashSet;
    use std::path::Path;

    use super::{CacheAccess, CheckStatus, CiOptions, RunUpdates, Runner};

    pub(crate) enum Machine {}

    impl Machine {
        pub(crate) fn open(_: &Path, _: &Path, _: &Path, _: &CiOptions) -> anyhow::Result<Self> {
            anyhow::bail!("Sandbox CI requires x86_64 or aarch64 Linux")
        }

        pub(in crate::server) fn image_id(&self) -> &str {
            match *self {}
        }

        pub(in crate::server) fn collect_caches(&self, _: &HashSet<String>) -> anyhow::Result<()> {
            match *self {}
        }
    }

    pub(in crate::server) fn clear_build_cache(_: &Path, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("Sandbox CI requires x86_64 or aarch64 Linux")
    }

    pub(crate) enum PreparedGuest {}

    impl PreparedGuest {
        pub(crate) async fn close(self) {
            match self {}
        }
    }

    pub(crate) async fn start(
        _: &crate::AppState,
        runner: &Runner,
        _: &crate::server::typeid::ProjectId,
        _: &Path,
        _: &str,
        _: CacheAccess,
    ) -> anyhow::Result<PreparedGuest> {
        match runner.machine {}
    }

    pub(crate) async fn check(
        guest: &PreparedGuest,
        _: &[&str],
        _: Option<&RunUpdates>,
    ) -> (CheckStatus, String, Option<String>, Option<String>) {
        match *guest {}
    }

    pub(crate) async fn check_with_options(
        guest: &PreparedGuest,
        _: &[&str],
        _: bool,
        _: Option<&RunUpdates>,
    ) -> (CheckStatus, String, Option<String>, Option<String>) {
        match *guest {}
    }

    pub(crate) struct DebugSnapshotMeta {
        pub build_dirs: Vec<String>,
        pub size_bytes: u64,
        pub image_id: String,
    }

    pub(crate) async fn capture_debug_snapshot(
        guest: &PreparedGuest,
        _: &Path,
    ) -> anyhow::Result<Option<DebugSnapshotMeta>> {
        match *guest {}
    }

    pub(crate) async fn evaluate(
        guest: &PreparedGuest,
    ) -> Result<(Vec<u8>, String, u64, Option<u64>), (CheckStatus, String)> {
        match *guest {}
    }

    pub(crate) struct RebuildResult {
        pub drv_path: String,
        pub store_path: Option<String>,
        pub status: &'static str,
        pub original_nar: Option<Vec<u8>>,
        pub check_nar: Option<Vec<u8>>,
        pub log: String,
    }

    pub(crate) async fn rebuild(
        guest: &PreparedGuest,
        _: &[&str],
    ) -> anyhow::Result<Vec<RebuildResult>> {
        match *guest {}
    }

    pub(crate) async fn export_cache(
        _: &Runner,
        guest: &PreparedGuest,
        _: &[&str],
    ) -> anyhow::Result<std::fs::File> {
        match *guest {}
    }
}

pub(crate) struct LiveRunState {
    pub(super) run: CheckRun,
    pub(super) graph: Option<BuildGraph>,
}

pub(super) type RunUpdates = tokio::sync::watch::Sender<Arc<LiveRunState>>;

struct LiveCheck {
    proposal: String,
    commit: String,
    updates: tokio::sync::watch::Receiver<Arc<LiveRunState>>,
}

/// Adds the `columns` that `table` of an older database lacks, as nullable text.
pub(super) async fn add_missing_columns(
    db: &DatabaseConnection,
    table: &str,
    columns: &[&str],
) -> Result<(), DbErr> {
    #[derive(FromQueryResult)]
    struct Column {
        name: String,
    }
    let present = Column::find_by_statement(statement(
        "SELECT name FROM pragma_table_info(?)",
        [table.into()],
    ))
    .all(db)
    .await?;
    for column in columns {
        if !present.iter().any(|present| present.name == *column) {
            db.execute_raw(statement(
                &format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"),
                [],
            ))
            .await?;
        }
    }
    Ok(())
}

pub(crate) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS proposal_ci_runs (
             proposal_id TEXT NOT NULL REFERENCES proposals (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('running', 'passed', 'failed', 'timed_out', 'error')),
             log TEXT NOT NULL DEFAULT '',
             elapsed_ms INTEGER,
             base_commit_id TEXT,
             report TEXT,
             build_graph TEXT,
             PRIMARY KEY (proposal_id, commit_id)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    // Runs recorded before candidate identity, structured reports, build graphs, and remote
    // runners existed stay compatible; missing columns are added non-destructively.
    add_missing_columns(
        db,
        "proposal_ci_runs",
        &[
            "base_commit_id",
            "report",
            "build_graph",
            "target_system",
            "runner_id",
        ],
    )
    .await?;
    // Remote runners may execute checks for multiple proposals concurrently; the in-process local
    // runner (`runner_id IS NULL`) still has a single active slot enforced by SQLite.
    db.execute_raw(statement("DROP INDEX IF EXISTS proposal_ci_one_active", []))
        .await?;
    db.execute_raw(statement(
        "CREATE UNIQUE INDEX IF NOT EXISTS proposal_ci_one_local_active
         ON proposal_ci_runs (status) WHERE status = 'running' AND runner_id IS NULL",
        [],
    ))
    .await?;
    automation::sync_schema(db).await
}

pub(crate) async fn mark_interrupted(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "UPDATE proposal_ci_runs SET status = 'error', log = 'The server stopped before this run completed.' WHERE status = 'running'",
        [],
    ))
    .await?;
    automation::recover(db).await
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, sea_orm::EnumIter, sea_orm::DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
pub enum CheckStatus {
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Error,
}

#[treat::schema]
#[derive(Clone)]
pub struct CheckRun {
    pub status: CheckStatus,
    pub log: String,
    pub elapsed_ms: Option<i32>,
    pub report: Option<CheckReportHead>,
    pub graph: Option<BuildGraphHead>,
    pub target_system: Option<String>,
    pub runner_name: Option<String>,
    /// Backing `sandbox_jobs.id` when available, used for failed-build debug sessions.
    pub job_id: Option<i64>,
}

/// Incremental SSE event streamed by `/api/ci/events`.
#[treat::schema]
#[derive(Clone)]
pub struct CheckStreamEvent {
    /// Full state snapshot on initial connect or terminal completion.
    pub snapshot: Option<CheckRun>,
    /// Full build graph accompanying `snapshot` when available.
    pub snapshot_graph: Option<BuildGraph>,
    /// New suffix appended to `log` since the previous event.
    pub log_append: Option<String>,
    /// Full log replacement when earlier lines were truncated or replaced.
    pub log_reset: Option<String>,
    /// Changed build graph nodes and new diagnostics since the previous event.
    pub graph_delta: Option<BuildGraphDelta>,
}

impl CheckRun {
    pub(super) fn running(log: String) -> Self {
        Self {
            status: CheckStatus::Running,
            log,
            elapsed_ms: None,
            report: None,
            graph: None,
            target_system: None,
            runner_name: None,
            job_id: None,
        }
    }

    fn pending(&self) -> bool {
        matches!(self.status, CheckStatus::Queued | CheckStatus::Running)
    }
}

/// A run as stored, with the JSON of its report and build graph.
#[derive(Clone, FromQueryResult)]
struct StoredRun {
    status: CheckStatus,
    log: String,
    elapsed_ms: Option<i32>,
    report: Option<String>,
    build_graph: Option<String>,
    target_system: Option<String>,
    runner_name: Option<String>,
    job_id: Option<i64>,
}

impl From<StoredRun> for CheckRun {
    fn from(run: StoredRun) -> Self {
        Self {
            status: run.status,
            log: run.log,
            elapsed_ms: run.elapsed_ms,
            report: run.report.as_deref().and_then(CheckReportHead::of),
            graph: run.build_graph.as_deref().and_then(BuildGraphHead::of),
            target_system: run.target_system,
            runner_name: run.runner_name,
            job_id: run.job_id,
        }
    }
}

#[derive(Clone, FromQueryResult)]
pub(crate) struct RecordedRun {
    pub base_commit_id: Option<String>,
    pub status: CheckStatus,
}

/// `message`, then `detail` on the following lines when there is any.
pub(super) fn with_detail(message: String, detail: &str) -> String {
    if detail.is_empty() {
        message
    } else {
        format!("{message}\n{detail}")
    }
}

/// Starts `log` with `head`, dropping the start of `log` so the result fits [`MAX_LOG_BYTES`].
pub(super) fn prefix_tail(log: &mut String, head: &str) {
    let keep = MAX_LOG_BYTES.saturating_sub(head.len());
    let cut = log.ceil_char_boundary(log.len().saturating_sub(keep));
    log.replace_range(..cut, head);
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct ProposalSystemRun {
    pub system: String,
    pub status: CheckStatus,
    pub runner_name: Option<String>,
}

#[treat::schema]
pub struct ProposalCheck {
    /// The project is a wiki, which has no checks, also on a server that runs them.
    pub wiki: bool,
    pub enabled: bool,
    pub can_run: bool,
    pub run: Option<CheckRun>,
    pub system_runs: Vec<ProposalSystemRun>,
}

async fn can_maintain(state: &AppState, viewer: &SignedIn, path: &str) -> ApiResult<bool> {
    Ok(read_project_header(&state.db, viewer.user(), path)
        .await?
        .is_some_and(|header| header.can_maintain))
}

#[treat::rpc]
pub async fn proposal_check(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
) -> ApiResult<ProposalCheck> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    let wiki = is_wiki(&path);
    let enabled = !wiki
        && (state.ci.is_some()
            || super::ci_runners::has_enabled_runner(&state.db, Some(&project.id)).await?);
    let can_run = enabled && can_maintain(state, &viewer.0, &path).await?;
    let (run, system_runs) = match proposal_id(&state.db, &project.id, number).await? {
        Some(proposal) => (
            read_run(state, &project.id, &proposal, &commit).await?,
            read_proposal_system_runs(&state.db, &proposal, &commit).await?,
        ),
        None => (None, Vec::new()),
    };
    Ok(ProposalCheck {
        wiki,
        enabled,
        can_run,
        run,
        system_runs,
    })
}

/// The test results of the run of proposal `#number` at `commit`, whose [`CheckRun::report`] has
/// the `id`. Another run may have replaced it.
#[treat::rpc(browser)]
pub async fn proposal_check_report(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
    id: String,
) -> ApiResult<CheckReport> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    let report = match proposal_id(&state.db, &project.id, number).await? {
        Some(proposal) => stored_report(&state.db, proposal.as_str(), &commit, &id).await?,
        None => None,
    };
    report.ok_or_else(|| {
        ApiError::not_found("report_not_found", "This run was replaced by a newer one")
    })
}

/// The structured build graph of the run of proposal `#number` at `commit`, whose
/// [`CheckRun::graph`] has the `id`. Another run may have replaced it.
#[treat::rpc(browser)]
pub async fn proposal_check_graph(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
    id: String,
) -> ApiResult<BuildGraph> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    let graph = match proposal_id(&state.db, &project.id, number).await? {
        Some(proposal) => stored_graph(&state.db, proposal.as_str(), &commit, &id).await?,
        None => None,
    };
    graph.ok_or_else(|| {
        ApiError::not_found("graph_not_found", "This run was replaced by a newer one")
    })
}

async fn stored_graph(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
    id: &str,
) -> Result<Option<BuildGraph>, DbErr> {
    let row = db
        .query_one_raw(statement(
            "SELECT build_graph FROM proposal_ci_runs
             WHERE proposal_id = ? AND commit_id = ? AND build_graph IS NOT NULL",
            [proposal.into(), commit.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    let json: String = row.try_get_by_index(0)?;
    if BuildGraphHead::of(&json).is_none_or(|head| head.id != id) {
        return Ok(None);
    }
    Ok(BuildGraph::parse(&json).ok())
}

async fn stored_report(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
    id: &str,
) -> Result<Option<CheckReport>, DbErr> {
    let row = db
        .query_one_raw(statement(
            "SELECT report FROM proposal_ci_runs
             WHERE proposal_id = ? AND commit_id = ? AND report IS NOT NULL",
            [proposal.into(), commit.into()],
        ))
        .await?;
    let Some(row) = row else { return Ok(None) };
    let json: String = row.try_get_by_index(0)?;
    if CheckReportHead::of(&json).is_none_or(|head| head.id != id) {
        return Ok(None);
    }
    Ok(CheckReport::parse(&json).ok())
}

async fn proposal_id(
    db: &DatabaseConnection,
    project: &ProjectId,
    number: i64,
) -> Result<Option<ProposalId>, DbErr> {
    let Ok(number) = i32::try_from(number) else {
        return Ok(None);
    };
    let row = rows::by_number(db, project, number).await?;
    Ok(row.map(|row| row.proposal.id))
}

async fn read_proposal_system_runs(
    db: &DatabaseConnection,
    proposal: &ProposalId,
    commit: &str,
) -> Result<Vec<ProposalSystemRun>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        target_system: String,
        status: CheckStatus,
        runner_name: Option<String>,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT j.target_system, j.status,
                COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' THEN 'local' ELSE NULL END) AS runner_name
         FROM sandbox_jobs j
         LEFT JOIN ci_runners r ON r.id = j.runner_id
         WHERE j.proposal_id = ? AND j.commit_id = ? AND j.kind = 'proposal'
         ORDER BY j.id DESC",
        [proposal.as_str().into(), commit.into()],
    ))
    .all(db)
    .await?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for row in rows {
        if seen.insert(row.target_system.clone()) {
            out.push(ProposalSystemRun {
                system: row.target_system,
                status: row.status,
                runner_name: row.runner_name,
            });
        }
    }
    out.sort_by(|a, b| a.system.cmp(&b.system));
    Ok(out)
}

async fn read_run_with_graph(
    state: &AppState,
    project: &ProjectId,
    proposal: &ProposalId,
    commit: &str,
) -> Result<Option<(CheckRun, Option<BuildGraph>)>, DbErr> {
    let ci_enabled = state.ci.is_some()
        || super::ci_runners::has_enabled_runner(&state.db, Some(project)).await?;
    let row = StoredRun::find_by_statement(statement(
        "SELECT p.status, p.log, p.elapsed_ms, p.report, p.build_graph,
                COALESCE(p.target_system, 'x86_64-linux') AS target_system,
                COALESCE(r.name, CASE WHEN p.runner_id IS NULL THEN 'local' ELSE NULL END) AS runner_name,
                (SELECT MAX(j2.id) FROM sandbox_jobs j2 WHERE j2.proposal_id = p.proposal_id AND j2.commit_id = p.commit_id) AS job_id
         FROM proposal_ci_runs p
         LEFT JOIN ci_runners r ON r.id = p.runner_id
         WHERE p.proposal_id = ?1 AND p.commit_id = ?2 AND p.status = 'running'
         UNION ALL
         SELECT 'queued', '', NULL, NULL, NULL, j.target_system, NULL, j.id FROM sandbox_jobs j
         WHERE j.proposal_id = ?1 AND j.commit_id = ?2 AND j.status IN ('queued', 'running') AND ?3
         UNION ALL
         SELECT p.status, p.log, p.elapsed_ms, p.report, p.build_graph,
                COALESCE(p.target_system, 'x86_64-linux') AS target_system,
                COALESCE(r.name, CASE WHEN p.runner_id IS NULL THEN 'local' ELSE NULL END) AS runner_name,
                (SELECT MAX(j2.id) FROM sandbox_jobs j2 WHERE j2.proposal_id = p.proposal_id AND j2.commit_id = p.commit_id) AS job_id
         FROM proposal_ci_runs p
         LEFT JOIN ci_runners r ON r.id = p.runner_id
         WHERE p.proposal_id = ?1 AND p.commit_id = ?2
         UNION ALL
         SELECT j.status, coalesce(j.log, ''), NULL, NULL, j.build_graph, j.target_system, r.name, j.id
         FROM sandbox_jobs j
         LEFT JOIN ci_runners r ON r.id = j.runner_id
         WHERE j.proposal_id = ?1 AND j.commit_id = ?2 AND j.status = 'error'
         LIMIT 1",
        [proposal.as_str().into(), commit.into(), ci_enabled.into()],
    ))
    .one(&state.db)
    .await?;
    Ok(row.map(|stored| {
        let graph = stored
            .build_graph
            .as_deref()
            .and_then(|json| BuildGraph::parse(json).ok());
        (CheckRun::from(stored), graph)
    }))
}

async fn read_run(
    state: &AppState,
    project: &ProjectId,
    proposal: &ProposalId,
    commit: &str,
) -> Result<Option<CheckRun>, DbErr> {
    Ok(read_run_with_graph(state, project, proposal, commit)
        .await?
        .map(|(run, _)| run))
}

/// An SQL expression: the [`CheckStatus`] of the run of a proposal's commit that [`read_run`]
/// picks, or `NULL` without one. The arguments are SQL expressions: the proposal's ID, the commit
/// ID, and whether this server runs CI.
pub(crate) fn run_status_sql(proposal: &str, commit: &str, enabled: &str) -> String {
    let run = format!(
        "SELECT status FROM proposal_ci_runs WHERE proposal_id = {proposal} AND commit_id = {commit}"
    );
    let job = format!("FROM sandbox_jobs WHERE proposal_id = {proposal} AND commit_id = {commit}");
    format!(
        "coalesce(({run} AND status = 'running'),
             (SELECT 'queued' {job} AND status IN ('queued', 'running') AND {enabled} LIMIT 1),
             ({run}),
             (SELECT status {job} AND status = 'error' LIMIT 1))"
    )
}

pub(crate) async fn recorded_run(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
) -> Result<Option<RecordedRun>, DbErr> {
    RecordedRun::find_by_statement(statement(
        "SELECT base_commit_id, status FROM proposal_ci_runs
         WHERE proposal_id = ? AND commit_id = ? AND status != 'running'",
        [proposal.into(), commit.into()],
    ))
    .one(db)
    .await
}

/// The incremental events of the check of proposal `#number` of `project` at `commit` until it
/// ends, or until `user` may no longer read the project. The caller has checked that they may now.
/// A move of the project changes nothing, whatever is at its path then.
pub(crate) async fn follow(
    state: &AppState,
    user: &UserId,
    project: &ProjectId,
    number: i64,
    commit: &str,
) -> treat::Result<impl futures::Stream<Item = treat::stream::StreamEvent<CheckStreamEvent>> + use<>>
{
    use futures::StreamExt as _;
    let proposal = proposal_id(&state.db, project, number)
        .await?
        .ok_or_else(treat::not_found)?;
    let (mut initial, mut initial_graph) = read_run_with_graph(state, project, &proposal, commit)
        .await?
        .ok_or_else(treat::not_found)?;
    let subscribe_live = |state: &AppState, proposal: &ProposalId, commit: &str| {
        state
            .ci
            .as_ref()
            .and_then(|runner| {
                runner
                    .live
                    .lock()
                    .as_ref()
                    .filter(|job| job.proposal == proposal.as_str() && job.commit == commit)
                    .map(|job| job.updates.clone())
            })
            .or_else(|| state.runner_hub.subscribe_live(proposal.as_str(), commit))
    };
    let initial_live = subscribe_live(state, &proposal, commit);
    if let Some(rx) = &initial_live {
        let current = rx.borrow().clone();
        initial = current.run.clone();
        initial_graph = current.graph.clone();
    }
    let pending = initial.pending();
    let prev_log = initial.log.clone();
    let prev_graph = initial_graph.clone();
    let first = CheckStreamEvent {
        snapshot: Some(initial),
        snapshot_graph: initial_graph,
        log_append: None,
        log_reset: None,
        graph_delta: None,
    };
    let target = (
        state.clone(),
        user.clone(),
        project.clone(),
        proposal,
        commit.to_owned(),
    );
    let rest = futures::stream::unfold(
        pending.then_some((target, initial_live, prev_log, prev_graph)),
        |next| async move {
            let (target, mut live, mut prev_log, mut prev_graph) = next?;
            let (state, user, project, proposal, commit) = &target;
            let (run, graph) = if let Some(rx) = live.as_mut() {
                rx.changed().await.ok()?;
                let current = rx.borrow_and_update().clone();
                (current.run.clone(), current.graph.clone())
            } else {
                loop {
                    live = state
                        .ci
                        .as_ref()
                        .and_then(|runner| {
                            runner
                                .live
                                .lock()
                                .as_ref()
                                .filter(|job| {
                                    job.proposal == proposal.as_str() && job.commit == *commit
                                })
                                .map(|job| job.updates.clone())
                        })
                        .or_else(|| state.runner_hub.subscribe_live(proposal.as_str(), commit));
                    if let Some(rx) = live.as_mut() {
                        let current = rx.borrow_and_update().clone();
                        break (current.run.clone(), current.graph.clone());
                    }
                    let (current, current_graph) =
                        read_run_with_graph(state, project, proposal, commit)
                            .await
                            .ok()??;
                    if !current.pending() {
                        break (current, current_graph);
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            };
            if !access::may_read(&state.db, user, project).await.ok()? {
                return None;
            }
            let event = if !run.pending() {
                CheckStreamEvent {
                    snapshot: Some(run.clone()),
                    snapshot_graph: graph.clone(),
                    log_append: None,
                    log_reset: None,
                    graph_delta: None,
                }
            } else {
                let (log_append, log_reset) = if run.log == prev_log {
                    (None, None)
                } else if run.log.starts_with(&prev_log) {
                    (Some(run.log[prev_log.len()..].to_owned()), None)
                } else {
                    (None, Some(run.log.clone()))
                };
                let graph_delta = graph
                    .as_ref()
                    .filter(|next_graph| prev_graph.as_ref() != Some(*next_graph))
                    .map(|next_graph| next_graph.delta_from(prev_graph.as_ref()));
                prev_log = run.log.clone();
                prev_graph = graph;
                CheckStreamEvent {
                    snapshot: None,
                    snapshot_graph: None,
                    log_append,
                    log_reset,
                    graph_delta,
                }
            };
            let next = run
                .pending()
                .then_some((target, live, prev_log, prev_graph));
            Some((treat::stream::StreamEvent::new(event), next))
        },
    );
    Ok(futures::stream::once(async { treat::stream::StreamEvent::new(first) }).chain(rest))
}

#[treat::schema]
pub struct RunProposalCheckForm {
    pub path: String,
    #[check(min(1))]
    pub number: i32,
    pub commit: String,
    pub group: String,
}

#[treat::rpc(browser)]
pub async fn run_proposal_check(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<RunProposalCheckForm>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let path = access::project_path(state, &viewer.user().id, &form.path).await?;
    if is_wiki(path.as_str()) {
        return Err(ApiError::bad_request("ci_disabled", "A wiki has no sandbox checks").into());
    }
    if !can_maintain(state, &viewer.0, &form.path).await? {
        return Err(ApiError::forbidden("Only project maintainers can run checks").into());
    }
    let user = viewer.user();
    let project_row = access::readable(&state.db, &viewer.user().id, &form.path).await?;
    let project_id = project_row.id;
    let detail = crate::server::proposals::service::detail(state, user, &path, form.number).await?;
    let has_remote = super::ci_runners::has_enabled_runner(&state.db, Some(&project_id))
        .await
        .map_err(ApiError::from)?;
    if state.ci.is_none() && !has_remote {
        return Err(ApiError::bad_request("ci_disabled", "Sandbox CI is not enabled").into());
    }
    let is_current = detail.groups.iter().any(|group| {
        group.id == form.group
            && group.gates.is_some()
            && group.tip_commit_id.as_deref() == Some(&form.commit)
    });
    if !is_current {
        return Err(ApiError::conflict(
            "stale_state",
            "The check target changed. Refresh the proposal and try again.",
        )
        .into());
    }
    let base = detail.proposal.base_commit_id.clone().ok_or_else(|| {
        ApiError::conflict(
            "target_missing",
            "The proposal's target bookmark is unavailable",
        )
    })?;
    if let Some(runner) = state.ci.clone()
        && let Ok(permit) = runner.slot.clone().try_acquire_owned()
    {
        if !claim(&state.db, &detail.proposal.id, &form.commit, &base)
            .await
            .map_err(ApiError::from)?
        {
            return Err(busy().into());
        }
        let state = state.clone();
        let updates = live_updates(&runner, detail.proposal.id.clone(), &form.commit);
        tokio::spawn(async move {
            let _permit = permit;
            let job_id: Option<i64> = state
                .db
                .query_one_raw(statement(
                    "SELECT MAX(id) FROM sandbox_jobs WHERE proposal_id = ? AND commit_id = ?",
                    [
                        detail.proposal.id.as_str().into(),
                        form.commit.as_str().into(),
                    ],
                ))
                .await
                .ok()
                .flatten()
                .and_then(|row| row.try_get_by_index(0).ok());
            run(
                &state,
                &runner,
                detail.proposal.id,
                form.commit,
                job_id,
                updates,
            )
            .await;
            collect_caches(&state, &runner).await;
        });
        return Ok(());
    }
    if !has_remote {
        return Err(busy().into());
    }
    // Enqueue onto sandbox_jobs for remote runners.
    let systems = super::ci_runners::eligible_systems(&state.db, &project_id, state.ci.is_some())
        .await
        .map_err(ApiError::from)?;
    let target_system = systems
        .iter()
        .find(|s| s.as_str() == "x86_64-linux")
        .or_else(|| systems.first())
        .map(String::as_str)
        .unwrap_or("x86_64-linux");
    let key = format!(
        "manual:{}:{}:{}",
        detail.proposal.id,
        form.commit,
        crate::server::storage::now_millis()
    );
    state
        .db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, proposal_id, proposal_number, commit_id, before_commit, target_system)
             VALUES (?, 'proposal', ?, ?, ?, ?, ?, ?)",
            [
                project_id.as_str().into(),
                key.into(),
                detail.proposal.id.as_str().into(),
                form.number.into(),
                form.commit.as_str().into(),
                base.as_str().into(),
                target_system.into(),
            ],
        ))
        .await
        .map_err(ApiError::from)?;
    state.runner_hub.notify_jobs();
    Ok(())
}

/// Shrinks the dependency caches to their limits and deletes those of deleted projects. The
/// caller holds the slot, so no job uses them.
pub(super) async fn collect_caches(state: &AppState, runner: &Arc<Runner>) {
    let result = async {
        let projects = project_ids(&state.db).await?;
        let runner = runner.clone();
        tokio::task::spawn_blocking(move || runner.machine.collect_caches(&projects)).await?
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(
            error = format_args!("{error:#}"),
            "could not clean up the CI dependency caches"
        );
    }
}

async fn project_ids(db: &DatabaseConnection) -> Result<HashSet<String>, DbErr> {
    db.query_all_raw(statement("SELECT id FROM projects", []))
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index(0))
        .collect()
}

pub(super) fn live_updates(runner: &Runner, proposal: String, commit: &str) -> RunUpdates {
    let (updates, receive) = tokio::sync::watch::channel(Arc::new(LiveRunState {
        run: CheckRun::running(String::new()),
        graph: None,
    }));
    *runner.live.lock() = Some(LiveCheck {
        proposal,
        commit: commit.to_owned(),
        updates: receive,
    });
    updates
}

fn busy() -> ApiError {
    ApiError::conflict(
        "ci_busy",
        "A sandbox check is already running on this server",
    )
}

pub(super) async fn claim(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
    base: &str,
) -> Result<bool, DbErr> {
    let result = db.execute_raw(statement(
        "INSERT INTO proposal_ci_runs (proposal_id, commit_id, base_commit_id, status)
         SELECT ?, ?, ?, 'running' WHERE NOT EXISTS (SELECT 1 FROM proposal_ci_runs WHERE status = 'running')
         ON CONFLICT (proposal_id, commit_id) DO UPDATE SET status = 'running', log = '', elapsed_ms = NULL, report = NULL, build_graph = NULL, base_commit_id = ?",
        [proposal.into(), commit.into(), base.into(), base.into()],
    )).await?;
    Ok(result.rows_affected() == 1)
}

pub(super) async fn run(
    state: &AppState,
    runner: &Runner,
    proposal: String,
    commit: String,
    job_id: Option<i64>,
    updates: RunUpdates,
) -> CheckStatus {
    let start = Instant::now();
    let (status, log, report, build_graph) = match run_isolated(
        state, runner, &proposal, &commit, job_id, &updates,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%proposal, %commit, error = format_args!("{error:#}"), "sandbox CI could not run");
            (CheckStatus::Error, format!("{error:#}"), None, None)
        }
    };
    let elapsed = i32::try_from(start.elapsed().as_millis()).unwrap_or(i32::MAX);
    let parsed_graph = build_graph
        .as_deref()
        .and_then(|json| BuildGraph::parse(json).ok());
    let finished = StoredRun {
        status,
        log,
        elapsed_ms: Some(elapsed),
        report,
        build_graph,
        target_system: Some("x86_64-linux".to_owned()),
        runner_name: Some("local".to_owned()),
        job_id,
    };
    if let Err(error) = store(&state.db, &proposal, &commit, &finished).await {
        tracing::error!(%error, "failed to persist sandbox check result");
    }
    updates.send_replace(Arc::new(LiveRunState {
        run: finished.into(),
        graph: parsed_graph,
    }));
    *runner.live.lock() = None;
    status
}

/// The commits of `proposal` whose runs have a report.
pub(crate) async fn reported_commits(
    db: &DatabaseConnection,
    proposal: &ProposalId,
) -> Result<Vec<String>, DbErr> {
    db.query_all_raw(statement(
        "SELECT commit_id FROM proposal_ci_runs WHERE proposal_id = ? AND report IS NOT NULL",
        [proposal.as_str().into()],
    ))
    .await?
    .into_iter()
    .map(|row| row.try_get_by_index(0))
    .collect()
}

/// Clears the reports of the runs of `commits`, which keep their status and log.
pub(crate) async fn clear_reports(
    db: &DatabaseConnection,
    proposal: &ProposalId,
    commits: &[String],
) -> Result<(), DbErr> {
    for commit in commits {
        db.execute_raw(statement(
            "UPDATE proposal_ci_runs SET report = NULL WHERE proposal_id = ? AND commit_id = ?",
            [proposal.as_str().into(), commit.as_str().into()],
        ))
        .await?;
    }
    Ok(())
}

/// Ends the running check of `commit` with `run`.
async fn store(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
    run: &StoredRun,
) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "UPDATE proposal_ci_runs SET status = ?, log = ?, elapsed_ms = ?, report = ?, build_graph = ?
         WHERE proposal_id = ? AND commit_id = ? AND status = 'running'",
        [
            sea_orm::ActiveEnum::to_value(&run.status).into(),
            run.log.as_str().into(),
            run.elapsed_ms.into(),
            run.report.as_deref().into(),
            run.build_graph.as_deref().into(),
            proposal.into(),
            commit.into(),
        ],
    ))
    .await?;
    Ok(())
}

/// Maximum changed packages built during a proposal check for closure & CVE diffing (§9),
/// keeping proposal check runtime bounded.
const MAX_PROPOSAL_PACKAGES: usize = 16;

async fn run_isolated(
    state: &AppState,
    runner: &Runner,
    proposal: &str,
    commit: &str,
    job_id: Option<i64>,
    updates: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<String>, Option<String>)> {
    let checkout = export_proposal(state, proposal, commit).await?;
    if !checkout.has_nix_entrypoint()? {
        return Ok((CheckStatus::Passed, NO_FLAKE.into(), None, None));
    }
    updates.send_replace(Arc::new(LiveRunState {
        run: CheckRun::running("Preparing locked dependencies…".into()),
        graph: None,
    }));
    let consumer_project = rows::project_id(&checkout.project);
    let guest = guest::start(
        state,
        runner,
        &consumer_project,
        &checkout.source(),
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await?;

    // §9: Evaluate manifest so proposal checks also build changed packages and capture runtime
    // closure snapshots (without publishing to the binary cache) for closure & CVE diffing.
    let eval_manifest = guest::evaluate(&guest)
        .await
        .ok()
        .and_then(|(bytes, _, _, _)| String::from_utf8(bytes).ok());
    let (changed_drvs, drv_to_output) = match eval_manifest.as_deref() {
        Some(manifest_json) => {
            super::ci_automation::proposal_changed_packages(
                state,
                &checkout.project,
                &consumer_project,
                manifest_json,
                MAX_PROPOSAL_PACKAGES,
            )
            .await
        }
        None => (Vec::new(), Vec::new()),
    };
    let drv_refs: Vec<&str> = changed_drvs.iter().map(String::as_str).collect();
    let keep_failed = job_id.is_some();
    let result = guest::check_with_options(&guest, &drv_refs, keep_failed, Some(updates)).await;

    if result.0 == CheckStatus::Passed && !drv_refs.is_empty() {
        if let Ok(snap_bytes) = guest::snapshots(&guest, &drv_refs).await {
            super::ci_automation::record_proposal_snapshots(
                state,
                &checkout.project,
                &consumer_project,
                commit,
                &drv_to_output,
                &snap_bytes,
            )
            .await;
        }
    } else if matches!(result.0, CheckStatus::Failed | CheckStatus::TimedOut)
        && let Some(job_id) = job_id
    {
        super::ci_debug::capture_failure_snapshot(
            state,
            job_id,
            &consumer_project,
            commit,
            "x86_64-linux",
            &guest,
            result.3.as_deref(),
        )
        .await;
    }
    guest.close().await;
    Ok(result)
}

/// Exports `commit` of the proposal's project.
async fn export_proposal(
    state: &AppState,
    proposal: &str,
    commit: &str,
) -> anyhow::Result<Checkout> {
    let project: ProjectId = state
        .db
        .query_one_raw(statement(
            "SELECT w.project_id FROM proposals p JOIN work_items w ON w.id = p.work_item_id
             WHERE p.id = ?",
            [proposal.into()],
        ))
        .await?
        .context("The proposal no longer exists")?
        .try_get_by_index(0)?;
    export_source(state, &project, commit).await
}

/// The files of a commit in a temporary directory.
pub(super) struct Checkout {
    dir: Arc<tempfile::TempDir>,
    /// The project the commit was read from. Everything a job reads or writes for its project goes
    /// through this: another project may take the path while the job runs.
    pub(super) project: Arc<Project>,
}

impl Checkout {
    pub(super) fn source(&self) -> PathBuf {
        self.dir.path().join("source")
    }

    /// The project's name in the build cache.
    pub(super) fn cache(&self) -> String {
        cache_project(self.project.id)
    }

    /// Whether the commit has a flake at its root.
    pub(super) fn has_flake(&self) -> anyhow::Result<bool> {
        match self.source().join("flake.nix").symlink_metadata() {
            Ok(meta) => {
                ensure!(meta.is_file(), "The root flake.nix is not a regular file");
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Whether the commit has an evaluable Nix entrypoint at its root: either a regular
    /// `flake.nix`, or a regular `.tack/pins.toml` paired with a regular root `ci.nix` or
    /// `default.nix`. Without one, a job has nothing to run and passes with [`NO_FLAKE`].
    pub(super) fn has_nix_entrypoint(&self) -> anyhow::Result<bool> {
        if self.has_flake()? {
            return Ok(true);
        }
        let tack_dir = self.source().join(".tack");
        match tack_dir.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "The root .tack entry is not a directory"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        match tack_dir.join("pins.toml").symlink_metadata() {
            Ok(meta) => ensure!(meta.is_file(), ".tack/pins.toml is not a regular file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        }
        for name in ["ci.nix", "default.nix"] {
            match self.source().join(name).symlink_metadata() {
                Ok(meta) => {
                    ensure!(meta.is_file(), "The root {name} is not a regular file");
                    return Ok(true);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }
}

/// Exports `commit` of `project`, which may have moved since the job was queued.
pub(super) async fn export_source(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
) -> anyhow::Result<Checkout> {
    let temp = Arc::new(tempfile::Builder::new().prefix("shelter-ci-").tempdir()?);
    std::fs::create_dir(temp.path().join("source"))?;
    let id = CommitId::try_from_hex(commit).context("Invalid check commit")?;
    let project = tokio::time::timeout(EXPORT_TIMEOUT, export(state, project, id, temp.clone()))
        .await
        .context("Exporting the selected commit timed out")??;
    Ok(Checkout { dir: temp, project })
}

async fn export(
    state: &AppState,
    project: &ProjectId,
    id: CommitId,
    temp: Arc<tempfile::TempDir>,
) -> anyhow::Result<Arc<Project>> {
    let snapshot = state
        .registry
        .snapshot_by_id(StorageProjectId::new(*project.uuid().as_bytes()))
        .await
        .context("Could not open the project")?;
    snapshot
        .with_repo(move |repo| {
            futures::executor::block_on(async {
                let source = temp.path().join("source");
                let store = repo.store();
                let commit = store
                    .get_commit_async(&id)
                    .await
                    .context("Could not read the selected commit")?;
                ensure!(
                    !commit.has_conflict(),
                    "The selected commit contains conflicts"
                );
                let mut bytes_left = MAX_SOURCE_BYTES;
                // jj holds the folders around the one it lists.
                job::count_reads(job::Reads::Diff);
                for (index, (path, value)) in commit.tree().entries().enumerate() {
                    job::check()?;
                    ensure!(
                        index < MAX_SOURCE_ENTRIES,
                        "The selected commit has too many files for sandbox CI"
                    );
                    let destination = path.to_fs_path(&source)?;
                    std::fs::create_dir_all(destination.parent().context("Invalid source path")?)?;
                    match value?.as_resolved() {
                        Some(Some(TreeValue::File { id, executable, .. })) => {
                            let (data, size) = ShelterBackend::of(store)
                                .read_file_head(id, bytes_left)
                                .await?;
                            let size = usize::try_from(size)?;
                            ensure!(
                                size <= bytes_left && data.len() == size,
                                "The selected commit is too large for sandbox CI"
                            );
                            bytes_left -= size;
                            let mut file = std::fs::OpenOptions::new()
                                .write(true)
                                .create_new(true)
                                .open(&destination)?;
                            file.write_all(&data)?;
                            #[cfg(unix)]
                            if *executable {
                                file.set_permissions(std::fs::Permissions::from_mode(0o755))?;
                            }
                        }
                        #[cfg(unix)]
                        Some(Some(TreeValue::Symlink(id))) => {
                            let target = store.read_symlink(&path, id).await?;
                            ensure!(
                                target.len() <= bytes_left,
                                "The selected commit is too large for sandbox CI"
                            );
                            bytes_left -= target.len();
                            symlink(target, destination)?;
                        }
                        Some(Some(TreeValue::GitSubmodule(_))) => {
                            bail!("Sandbox CI does not fetch submodules")
                        }
                        _ => bail!("The selected commit has an unsupported tree entry"),
                    }
                }
                set_mtimes(&source, commit_mtime(&commit))?;
                anyhow::Ok(())
            })
        })
        .await
        .context("The commit export did not complete")??;
    Ok(snapshot.project().clone())
}

/// Gives `path` and everything below it the time `mtime`. A flake can read the newest one of its
/// source (`self.lastModified`), so without this its outputs would depend on when they were
/// evaluated and not only on the commit.
fn set_mtimes(path: &Path, mtime: u64) -> std::io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        for entry in std::fs::read_dir(path)? {
            set_mtimes(&entry?.path(), mtime)?;
        }
    }
    let time = filetime::FileTime::from_unix_time(mtime.cast_signed(), 0);
    filetime::set_symlink_file_times(path, time, time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_sandbox_slot_and_results_are_scoped_to_the_commit() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("CREATE TABLE proposals (id TEXT PRIMARY KEY); INSERT INTO proposals VALUES ('proposal')")
            .await.unwrap();
        sync_schema(&db).await.unwrap();
        let (first, second) = tokio::join!(
            claim(&db, "proposal", "first", "base"),
            claim(&db, "proposal", "second", "base")
        );
        let (claimed, waiting) = match (first.unwrap(), second.unwrap()) {
            (true, false) => ("first", "second"),
            (false, true) => ("second", "first"),
            results => panic!("expected exactly one active run, got {results:?}"),
        };
        mark_interrupted(&db).await.unwrap();
        assert!(claim(&db, "proposal", waiting, "base").await.unwrap());
        let previous: CheckRun = StoredRun::find_by_statement(statement(
            "SELECT status, log, elapsed_ms, report, build_graph, target_system, NULL AS runner_name
             FROM proposal_ci_runs WHERE proposal_id = ? AND commit_id = ?",
            ["proposal".into(), claimed.into()],
        )).one(&db).await.unwrap().unwrap().into();
        assert_eq!(previous.status, CheckStatus::Error);
        assert!(previous.log.contains("server stopped"));
    }

    #[tokio::test]
    async fn a_proposal_check_follows_its_project_to_another_path() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::Objects;
        use crate::tests::{create_project, update};

        let f = ProjectFixture::new("alice/props").await;
        let mut objects = Objects::new();
        let base = objects.commit_files(1, &[], "base", &[("a.txt", "a\n")]);
        let tip = objects.commit_files(2, &[&base], "tip", &[("a.txt", "b\n")]);
        let bookmarks = vec![
            update("main", None, Some(&base)),
            update("feature", None, Some(&tip)),
        ];
        f.push(objects, bookmarks).await;
        let tip = hex::encode(tip);
        let source = serde_json::json!({ "title": "t", "body": "", "cuts": [],
            "source": { "bookmark": "feature" } });
        let (status, detail) = f
            .rest(&f.alice, "POST", "proposals", &[], Some(source))
            .await;
        assert_eq!(status, 201, "{detail}");
        let proposal = f.row(1).await.unwrap().proposal.id;
        let id = f.project().await.id;
        let export = async || export_proposal(&f.state, proposal.as_str(), &tip).await;
        for moved in [false, true] {
            if moved {
                f.relocate("alice/old").await;
                create_project(&f.app, f.path).await;
            }
            let checkout = export().await.unwrap();
            assert_eq!(checkout.project.id, id, "{moved}");
            let read = std::fs::read_to_string(checkout.source().join("a.txt")).unwrap();
            assert_eq!(read, "b\n", "{moved}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_file_at_the_root_is_a_flake() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::Objects;
        use shelter_proto::ids::ObjectKind;

        let f = ProjectFixture::new("alice/props").await;
        let id = rows::project_id(&*f.project().await);
        for (index, (name, mode, expected)) in [
            ("a.txt", "100644", Some(false)),
            ("Flake.nix", "100644", Some(false)),
            ("flake.nix", "100644", Some(true)),
            ("flake.nix", "120000", None),
            ("flake.nix", "40000", None),
        ]
        .into_iter()
        .enumerate()
        {
            let mut objects = Objects::new();
            let entry = match mode {
                "100644" => objects.raw(ObjectKind::File, b"{ outputs = _: { }; }"),
                "120000" => objects.raw(ObjectKind::Symlink, b"missing"),
                _ => {
                    let file = objects.raw(ObjectKind::File, b"text");
                    objects.tree_entries(&[("100644", "flake.nix", &file)])
                }
            };
            let tree = objects.tree_entries(&[(mode, name, &entry)]);
            let seed = u8::try_from(index + 1).unwrap();
            let commit = objects.commit_with(seed, &[], &tree, 1, "", "1");
            let bookmark = format!("b{index}");
            f.push(
                objects,
                vec![crate::tests::update(&bookmark, None, Some(&commit))],
            )
            .await;
            let checkout = export_source(&f.state, &id, &hex::encode(commit))
                .await
                .unwrap();
            assert_eq!(checkout.has_flake().ok(), expected, "{name} {mode}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tack_entrypoint_requires_regular_pins_toml_and_nix_file() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::Objects;
        use shelter_proto::ids::ObjectKind;

        let f = ProjectFixture::new("alice/tack-ci").await;
        let id = rows::project_id(&*f.project().await);
        let cases: &[(&str, Option<&str>, Option<(&str, &str)>, Option<bool>)] = &[
            (
                "pins + ci.nix",
                Some("100644"),
                Some(("ci.nix", "100644")),
                Some(true),
            ),
            (
                "pins + default.nix",
                Some("100644"),
                Some(("default.nix", "100644")),
                Some(true),
            ),
            ("pins only", Some("100644"), None, Some(false)),
            (
                "default.nix only",
                None,
                Some(("default.nix", "100644")),
                Some(false),
            ),
            (
                "pins symlink",
                Some("120000"),
                Some(("default.nix", "100644")),
                None,
            ),
            (
                "ci.nix symlink",
                Some("100644"),
                Some(("ci.nix", "120000")),
                None,
            ),
        ];
        for (index, (label, pins_mode, entry, expected)) in cases.iter().enumerate() {
            let mut objects = Objects::new();
            let mut root_entries = Vec::new();
            let tack_dir_id;
            if let Some(mode) = pins_mode {
                let pins_obj = if *mode == "120000" {
                    objects.raw(ObjectKind::Symlink, b"../other")
                } else {
                    objects.raw(ObjectKind::File, b"[inputs]\n")
                };
                tack_dir_id = objects.tree_entries(&[(mode, "pins.toml", &pins_obj)]);
                root_entries.push(("40000", ".tack", tack_dir_id.as_ref()));
            }
            let entry_obj;
            if let Some((name, mode)) = entry {
                entry_obj = if *mode == "120000" {
                    objects.raw(ObjectKind::Symlink, b"other.nix")
                } else {
                    objects.raw(ObjectKind::File, b"{ packages = {}; }")
                };
                root_entries.push((mode, name, entry_obj.as_ref()));
            }
            let tree = objects.tree_entries(&root_entries);
            let seed = u8::try_from(index + 1).unwrap();
            let commit = objects.commit_with(seed, &[], &tree, 1, "", label);
            let bookmark = format!("t{index}");
            f.push(
                objects,
                vec![crate::tests::update(&bookmark, None, Some(&commit))],
            )
            .await;
            let checkout = export_source(&f.state, &id, &hex::encode(commit))
                .await
                .unwrap();
            assert_eq!(checkout.has_nix_entrypoint().ok(), *expected, "{label}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_exported_checkout_has_the_time_of_its_commit() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::Objects;
        use crate::tests::update;
        use shelter_proto::ids::ObjectKind;
        use std::os::unix::fs::MetadataExt as _;

        const TIME: i64 = 1_234_567_890;
        let f = ProjectFixture::new("alice/props").await;
        let mut objects = Objects::new();
        let file = objects.raw(ObjectKind::File, b"text");
        let link = objects.raw(ObjectKind::Symlink, b"missing");
        let inner = objects.tree_entries(&[("100755", "run", &file), ("120000", "link", &link)]);
        let tree = objects.tree_entries(&[("40000", "dir", &inner), ("100644", "file", &file)]);
        let commit = objects.commit_with(1, &[], &tree, TIME, "", "1");
        f.push(objects, vec![update("main", None, Some(&commit))])
            .await;
        let id = rows::project_id(&*f.project().await);
        let commit = hex::encode(commit);
        let checkout = export_source(&f.state, &id, &commit).await.unwrap();
        for path in ["", "file", "dir", "dir/run", "dir/link"] {
            let meta = checkout.source().join(path).symlink_metadata().unwrap();
            assert_eq!(meta.mtime(), TIME, "{path:?}");
        }
    }

    #[tokio::test]
    async fn only_the_tips_of_groups_keep_their_reports() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::{Objects, change};
        use crate::tests::update;

        let f = ProjectFixture::new("alice/props").await;
        f.configure(|row| row.trunk_merge_approvals_required = sea_orm::Set(0))
            .await;
        let mut objects = Objects::new();
        let base = objects.commit_files(1, &[], "base", &[("a.txt", "a\n")]);
        let first = objects.commit_files(2, &[&base], "first", &[("a.txt", "b\n")]);
        let second = objects.commit_files(3, &[&first], "second", &[("a.txt", "c\n")]);
        let bookmarks = vec![
            update("main", None, Some(&base)),
            update("feature", None, Some(&second)),
        ];
        f.push(objects, bookmarks).await;
        let body = serde_json::json!({ "title": "t", "cuts": [change(2)],
            "source": { "bookmark": "feature" } });
        let (status, detail) = f.rest(&f.alice, "POST", "proposals", &[], Some(body)).await;
        assert_eq!(status, 201, "{detail}");
        let proposal = f.row(1).await.unwrap().proposal.id;
        let report = async |commit: &[u8]| {
            let sql = "INSERT INTO proposal_ci_runs (proposal_id, commit_id, status, report)
                 VALUES (?, ?, 'passed', '{}')";
            let values = [proposal.as_str().into(), hex::encode(commit).into()];
            f.state
                .db
                .execute_raw(statement(sql, values))
                .await
                .unwrap();
        };
        let reported = async || {
            let mut commits = reported_commits(&f.state.db, &proposal).await.unwrap();
            commits.sort();
            commits
        };
        let ids = |commits: &[&[u8]]| {
            let mut ids: Vec<String> = commits.iter().map(hex::encode).collect();
            ids.sort();
            ids
        };
        report(&first).await;
        report(&second).await;

        // The first group stays as it is.
        let mut objects = Objects::new();
        let amended = objects.commit_files(3, &[&first], "second", &[("a.txt", "d\n")]);
        let moved = vec![update("feature", Some(&second), Some(&amended))];
        f.push(objects, moved).await;
        assert_eq!(reported().await, ids(&[&first]));

        // It lands: its tip is that of a merged group now.
        report(&amended).await;
        let body = serde_json::json!({ "head_commit_id": hex::encode(&amended), "groups": 1 });
        let (status, merged) = f
            .rest(&f.alice, "POST", "proposals/1/merge", &[], Some(body))
            .await;
        assert_eq!(status, 200, "{merged}");
        assert_eq!(reported().await, ids(&[&first, &amended]));

        let mut objects = Objects::new();
        let last = objects.commit_files(3, &[&first], "second", &[("a.txt", "e\n")]);
        let moved = vec![update("feature", Some(&amended), Some(&last))];
        f.push(objects, moved).await;
        assert_eq!(reported().await, ids(&[&first]));
    }

    #[tokio::test]
    async fn a_stored_report_is_read_back_until_the_next_run() {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("CREATE TABLE proposals (id TEXT PRIMARY KEY); INSERT INTO proposals VALUES ('proposal')")
            .await.unwrap();
        sync_schema(&db).await.unwrap();
        let json = r#"{"summary":{"passed":5000,"failed":0,"skipped":0,"error":0,"flaky":0},
            "results":[{"check":"unit","name":"a","status":"passed"}]}"#;
        let report = CheckReport::parse(json).unwrap();
        let old = r#"{"results":[{"check":"unit","name":"a","status":"passed"}]}"#;
        let id = CheckReportHead::of(json).unwrap().id;
        for (stored, expected) in [(Some(json), Some(&report)), (Some(old), None), (None, None)] {
            assert!(claim(&db, "proposal", "tip", "base").await.unwrap());
            let left = stored_report(&db, "proposal", "tip", &id).await.unwrap();
            assert_eq!(left, None, "the previous run's");
            let run = StoredRun {
                status: CheckStatus::Failed,
                log: String::new(),
                elapsed_ms: Some(1),
                report: stored.map(str::to_owned),
                build_graph: None,
                target_system: None,
                runner_name: None,
                job_id: None,
            };
            store(&db, "proposal", "tip", &run).await.unwrap();
            let read = stored_report(&db, "proposal", "tip", &id).await.unwrap();
            assert_eq!(read.as_ref(), expected, "{stored:?}");
            let other = stored_report(&db, "proposal", "tip", "another run").await;
            assert_eq!(other.unwrap(), None, "{stored:?}");
            let head = CheckRun::from(run).report;
            assert_eq!(
                head.map(|head| head.summary),
                expected.map(|report| report.summary)
            );
        }
    }

    #[test]
    fn a_prefixed_log_fits_the_limit() {
        let mut log = "x".repeat(MAX_LOG_BYTES);
        prefix_tail(&mut log, TRUNCATED);
        assert_eq!(log.len(), MAX_LOG_BYTES);
        assert!(log.starts_with(TRUNCATED));
        let mut short = "tail".to_owned();
        prefix_tail(&mut short, "head\n");
        assert_eq!(short, "head\ntail");
    }
}
