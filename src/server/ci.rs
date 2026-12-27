//! An advisory CI slot in shelter-server. Playpen runs each check in a disposable VM.

use super::ci_automation as automation;
use super::ci_automation::local_system;
pub(crate) use super::ci_automation::{queue_proposal, queue_trunk};
use super::ci_graph::{BuildGraph, BuildGraphDelta, BuildGraphHead};
use super::ci_options::CiOptions;
use super::ci_report::{CheckReport, CheckReportHead};
use super::ci_shelter_pins::{self, OutputAudience, require_ci_output, withheld_inputs};

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::repo::Repo as _;
use sea_orm::sea_query::StringLen;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, TransactionTrait as _};
use shelter_proto::runner::{BuildPlan, JobLimits};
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
use crate::server::storage::{ProjectId as StorageProjectId, now_millis};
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
/// Why neither this server nor a remote runner builds a commit with submodules.
pub(super) const NO_SUBMODULES: &str = "Sandbox CI does not fetch submodules";
/// The line that starts a log whose beginning was dropped.
pub(super) const TRUNCATED: &str = "[Earlier output truncated]\n";

pub(crate) struct Runner {
    pub(super) machine: guest::Machine,
    pub(super) slot: Arc<tokio::sync::Semaphore>,
    /// How many deployments wait for `slot` ([`Self::urgent_slot`]).
    wanted: AtomicUsize,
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
            wanted: AtomicUsize::new(0),
            live: parking_lot::Mutex::new(None),
        }))
    }

    /// Waits for the slot, and has the job that holds it make room if nobody waits for that one.
    pub(crate) async fn urgent_slot(
        &self,
    ) -> Result<tokio::sync::SemaphorePermit<'_>, tokio::sync::AcquireError> {
        struct Waits<'a>(&'a AtomicUsize);
        impl Drop for Waits<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        self.wanted.fetch_add(1, Ordering::Relaxed);
        let _waits = Waits(&self.wanted);
        self.slot.acquire().await
    }

    /// Whether someone waits in [`Self::urgent_slot`]. No queued job says so: a deployment runs already.
    pub(super) fn is_wanted(&self) -> bool {
        self.wanted.load(Ordering::Relaxed) > 0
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
    use std::time::Duration;

    use shelter_proto::runner::{ReproOutcome, ScipBuild};

    use super::{CacheAccess, CheckStatus, CiOptions, RunUpdates, Runner};

    pub(crate) enum Machine {}

    impl Machine {
        pub(crate) fn open(_: &Path, _: &Path, _: &Path, _: &CiOptions) -> anyhow::Result<Self> {
            anyhow::bail!("Sandbox CI requires x86_64 or aarch64 Linux")
        }

        pub(in crate::server) fn image_id(&self) -> &str {
            match *self {}
        }

        pub(crate) fn effects(&self) -> &shelter_effects::Executor {
            match *self {}
        }

        pub(crate) fn scratch(&self) -> &Path {
            match *self {}
        }

        pub(in crate::server) fn collect_caches(&self, _: &HashSet<String>) -> anyhow::Result<()> {
            match *self {}
        }
    }

    pub(in crate::server) fn clear_build_cache(_: &Path, _: &str) -> anyhow::Result<bool> {
        anyhow::bail!("Sandbox CI requires x86_64 or aarch64 Linux")
    }

    pub(in crate::server) fn evict_source_bundles(_: &Path, _: &str) -> anyhow::Result<()> {
        // No fetch ran here.
        Ok(())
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
        _: &super::Checkout,
        _: Option<i64>,
        _: Option<&str>,
        _: CacheAccess,
    ) -> anyhow::Result<PreparedGuest> {
        match runner.machine {}
    }

    pub(crate) async fn export_effect(
        guest: &PreparedGuest,
        _: &str,
        _: &Path,
    ) -> anyhow::Result<()> {
        match *guest {}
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

    pub(crate) async fn check_and_build(
        guest: &PreparedGuest,
        _: &[&str],
        _: Duration,
        _: bool,
        _: &RunUpdates,
    ) -> (CheckStatus, String, Option<String>, Option<String>) {
        match *guest {}
    }

    pub(crate) async fn snapshots(guest: &PreparedGuest, _: &[&str]) -> anyhow::Result<Vec<u8>> {
        match *guest {}
    }

    pub(crate) async fn build(guest: &PreparedGuest, _: &str, _: Duration) -> anyhow::Result<()> {
        match *guest {}
    }

    pub(crate) async fn build_scip(
        guest: &PreparedGuest,
        _: &ScipBuild,
        _: &Path,
        _: u64,
    ) -> anyhow::Result<()> {
        match *guest {}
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

    pub(crate) async fn rebuild(
        guest: &PreparedGuest,
        _: &str,
        _: Duration,
        _: u64,
        _: &Path,
    ) -> anyhow::Result<(ReproOutcome, u64)> {
        match *guest {}
    }

    /// Nothing here evaluates the path: it only finds a recorded output.
    pub(in crate::server) fn validate_attr_path(attr_path: &str) -> Result<&str, &'static str> {
        match attr_path.trim() {
            "" => Err("attribute path cannot be empty"),
            path => Ok(path),
        }
    }

    pub(crate) struct AttrEvaluation {
        pub value_json: Vec<u8>,
        pub diagnostics: String,
        pub duration_ms: u64,
        pub truncated: bool,
    }

    pub(crate) async fn eval_attr(
        guest: &PreparedGuest,
        _: &str,
        _: std::time::Duration,
        _: u64,
    ) -> Result<AttrEvaluation, (CheckStatus, String)> {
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

#[derive(Clone)]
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
    // Older servers claimed their only slot with these. Now the jobs say what runs.
    for index in ["proposal_ci_one_active", "proposal_ci_one_local_active"] {
        db.execute_raw(statement(format!("DROP INDEX IF EXISTS {index}"), []))
            .await?;
    }
    ci_shelter_pins::sync_schema(db).await?;
    automation::sync_schema(db).await
}

pub(crate) async fn mark_interrupted(db: &DatabaseConnection) -> Result<(), DbErr> {
    // Only older servers left such rows.
    db.execute_raw(statement(
        "UPDATE proposal_ci_runs SET status = 'error', log = 'The server stopped before this run completed.'
         WHERE status = 'running'",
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
    /// Full state snapshot on initial connect, when a queued run starts, and when it is over.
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
    /// Tells the run apart from another one of the same commit.
    fn identity(&self) -> (CheckStatus, Option<i64>, Option<String>, Option<String>) {
        (
            self.status,
            self.job_id,
            self.runner_name.clone(),
            self.target_system.clone(),
        )
    }

    /// Names the job of `stored`, the row of this run, whose live output doesn't tell it.
    fn with_job_of(mut self, stored: Self) -> Self {
        self.target_system = self.target_system.or(stored.target_system);
        self.runner_name = self.runner_name.or(stored.runner_name);
        self.job_id = self.job_id.or(stored.job_id);
        self
    }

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

    /// Leaves the status, for a viewer who may not see the rest, and `refusal` as the log.
    fn hide_output(&mut self, refusal: String) {
        self.log = refusal;
        self.report = None;
        self.graph = None;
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

/// How the checks of a proposal's commit stand on all systems together: see [`counted_checks`].
#[derive(Clone, FromQueryResult)]
pub(crate) struct RecordedRun {
    /// The base that all of them have, if it is the same one.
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
    /// It ended as an error because no runner was left to take it, so it doesn't count.
    pub no_runner: bool,
}

#[treat::schema]
pub struct ProposalCheck {
    /// The project is a wiki, which has no checks, also on a server that runs them.
    pub wiki: bool,
    pub enabled: bool,
    /// Why no check runs, or not on every system, if a runner is missing for that.
    pub notice: Option<String>,
    pub can_run: bool,
    pub run: Option<CheckRun>,
    pub system_runs: Vec<ProposalSystemRun>,
    /// For who can run checks: the private inputs that the commit's jobs don't get.
    pub private_inputs: Option<PrivateInputs>,
}

/// What a commit's jobs may fetch with the project's credentials beyond what trunk locks.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct PrivateInputs {
    /// The inputs that need the credentials and don't get them. A check started with
    /// [`RunProposalCheckForm::private_inputs`] allows them for this commit.
    pub withheld: Vec<String>,
    /// Who allowed the commit such inputs last.
    pub approved_by: Option<String>,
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
    let local = state.ci.is_some();
    // A check may wait for a paused runner.
    let systems = super::ci_runners::check_systems(&state.db, &project.id, local).await?;
    let enabled = !wiki && !systems.is_empty();
    let notice = if wiki {
        None
    } else {
        super::ci_runners::missing_runner(&state.db, &project.id, local).await?
    };
    let can_run = enabled && can_maintain(state, &viewer.0, &path).await?;
    let private_inputs = if can_run {
        let withheld = withheld_inputs(state, &project.id, &commit).await?.names;
        let approved_by =
            ci_shelter_pins::inputs_approved_by(&state.db, &project.id, &commit).await?;
        Some(PrivateInputs {
            withheld,
            approved_by,
        })
    } else {
        None
    };
    let (run, system_runs) = match proposal_id(&state.db, &project.id, number).await? {
        Some(proposal) => {
            let mut run = read_run(state, &proposal, &commit).await?;
            if let Some(run) = &mut run {
                let audience = OutputAudience::of(state, &project.id, &commit).await?;
                if let Some(refusal) = audience.refusal(&state.db, Some(&viewer.user().id)).await? {
                    run.hide_output(refusal);
                }
            }
            let systems = read_proposal_system_runs(&state.db, &proposal, &commit).await?;
            (run, systems)
        }
        None => (None, Vec::new()),
    };
    Ok(ProposalCheck {
        wiki,
        enabled,
        notice,
        can_run,
        run,
        system_runs,
        private_inputs,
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
    require_ci_output(state, Some(&viewer.user().id), &project.id, &commit).await?;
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
    require_ci_output(state, Some(&viewer.user().id), &project.id, &commit).await?;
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
        no_runner: bool,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT j.target_system, j.status, j.effects_ready AS no_runner,
                COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' AND j.attempt > 0 THEN 'local' ELSE NULL END) AS runner_name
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
                no_runner: row.no_runner,
            });
        }
    }
    out.sort_by(|a, b| a.system.cmp(&b.system));
    Ok(out)
}

/// The checks of `commit` on all systems together. Once they are over, it has the output of a system
/// where they failed, if there is one.
async fn read_run_with_graph(
    state: &AppState,
    proposal: &ProposalId,
    commit: &str,
) -> Result<Option<(CheckRun, Option<BuildGraph>)>, DbErr> {
    let local = state.ci.is_some();
    let recorded = recorded_run(&state.db, proposal.as_str(), commit, local).await?;
    let Some(RecordedRun { status, .. }) = recorded else {
        return Ok(None);
    };
    let pending = matches!(status, CheckStatus::Queued | CheckStatus::Running);
    let mut row = None;
    if !pending {
        row = StoredRun::find_by_statement(statement(
            "SELECT p.status, p.log, p.elapsed_ms, p.report, p.build_graph,
                    COALESCE(p.target_system, 'x86_64-linux') AS target_system,
                    COALESCE(r.name, CASE WHEN p.runner_id IS NULL AND coalesce(j.attempt, 1) > 0 THEN 'local' END) AS runner_name,
                    j.id AS job_id
             FROM proposal_ci_runs p
             LEFT JOIN ci_runners r ON r.id = p.runner_id
             LEFT JOIN sandbox_jobs j ON j.id = (
                 SELECT MAX(j2.id) FROM sandbox_jobs j2 WHERE j2.proposal_id = p.proposal_id AND j2.commit_id = p.commit_id
                     AND j2.target_system = COALESCE(p.target_system, 'x86_64-linux'))
             WHERE p.proposal_id = ? AND p.commit_id = ?",
            [proposal.as_str().into(), commit.into()],
        ))
        .one(&state.db)
        .await?;
    }
    if row.is_none() {
        // The live output of a pending one comes from elsewhere.
        row = StoredRun::find_by_statement(statement(
            "SELECT j.status, CASE WHEN ?4 THEN '' ELSE coalesce(j.log, '') END AS log,
                    NULL AS elapsed_ms, NULL AS report,
                    CASE WHEN NOT ?4 THEN j.build_graph END AS build_graph, j.target_system,
                    COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' AND j.attempt > 0 THEN 'local' END) AS runner_name,
                    j.id AS job_id
             FROM sandbox_jobs j
             LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.kind = 'proposal' AND j.proposal_id = ?1 AND j.commit_id = ?2 AND j.status = ?3
             ORDER BY j.id DESC LIMIT 1",
            [
                proposal.as_str().into(),
                commit.into(),
                sea_orm::ActiveEnum::to_value(&status).into(),
                pending.into(),
            ],
        ))
        .one(&state.db)
        .await?;
    }
    Ok(row.map(|mut stored| {
        stored.status = status;
        let graph = stored
            .build_graph
            .as_deref()
            .and_then(|json| BuildGraph::parse(json).ok());
        (CheckRun::from(stored), graph)
    }))
}

async fn read_run(
    state: &AppState,
    proposal: &ProposalId,
    commit: &str,
) -> Result<Option<CheckRun>, DbErr> {
    Ok(read_run_with_graph(state, proposal, commit)
        .await?
        .map(|(run, _)| run))
}

/// The scratch run of the job `job` and its build graph, without its live output.
async fn read_scratch_run(
    db: &DatabaseConnection,
    project: &ProjectId,
    job: i64,
) -> Result<Option<(CheckRun, Option<BuildGraph>)>, DbErr> {
    let row = StoredRun::find_by_statement(statement(
        "SELECT CASE j.status WHEN 'superseded' THEN 'error' ELSE j.status END AS status,
                CASE j.status WHEN 'superseded' THEN 'A newer run replaced this one before it started.'
                              ELSE coalesce(j.log, '') END AS log,
                NULL AS elapsed_ms, NULL AS report, j.build_graph, j.target_system,
                COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' AND j.attempt > 0 THEN 'local' END) AS runner_name,
                j.id AS job_id
         FROM sandbox_jobs j
         LEFT JOIN ci_runners r ON r.id = j.runner_id
         WHERE j.id = ? AND j.project_id = ? AND j.kind = 'scratch'",
        [job.into(), project.as_str().into()],
    ))
    .one(db)
    .await?;
    Ok(row.map(|stored| {
        let graph = stored.build_graph.as_deref();
        let graph = graph.and_then(|json| BuildGraph::parse(json).ok());
        (CheckRun::from(stored), graph)
    }))
}

/// The rows of `sandbox_jobs`, as `j`, that decide about a proposal's commit: the newest check for
/// each system. One that is queued for a system without a runner can't finish, so it doesn't count.
/// The arguments are SQL expressions: the proposal's ID, the commit ID, and whether this server runs
/// jobs itself.
fn counted_checks(proposal: &str, commit: &str, local: &str) -> String {
    format!(
        "FROM sandbox_jobs j
         WHERE j.kind = 'proposal' AND j.proposal_id = {proposal} AND j.commit_id = {commit}
           AND j.id = (SELECT max(o.id) FROM sandbox_jobs o
                       WHERE o.kind = 'proposal' AND o.proposal_id = j.proposal_id
                         AND o.commit_id = j.commit_id AND o.target_system = j.target_system)
           AND NOT {}",
        super::ci_runners::abandoned(local)
    )
}

/// An SQL expression: the [`CheckStatus`] of a proposal's commit on all systems together, or `NULL`
/// if it was never checked. It is pending until every system's check is over, and passed only if
/// each passed. A system whose last runner is gone only counts if there is no other. The page, the merge gate and the merge of lockfile updates all go by this. The
/// arguments are those of [`counted_checks`].
///
/// `effects_ready` marks a job that ended because its last runner was gone.
pub(crate) fn run_status_sql(proposal: &str, commit: &str, local: &str) -> String {
    let checks = counted_checks(proposal, commit, local);
    format!(
        "coalesce(
             (SELECT j.status {checks}
              ORDER BY j.effects_ready, CASE j.status WHEN 'running' THEN 0 WHEN 'queued' THEN 1 WHEN 'failed' THEN 2
                                     WHEN 'timed_out' THEN 3 WHEN 'passed' THEN 5 ELSE 4 END
              LIMIT 1),
             (SELECT status FROM proposal_ci_runs WHERE proposal_id = {proposal} AND commit_id = {commit}))"
    )
}

/// How the checks of `commit` of `proposal` stand, or `None` if it was never checked.
/// `local` says whether this server runs jobs itself.
pub(crate) async fn recorded_run(
    db: &impl ConnectionTrait,
    proposal: &str,
    commit: &str,
    local: bool,
) -> Result<Option<RecordedRun>, DbErr> {
    let sql = format!(
        "SELECT status, base_commit_id FROM (
             SELECT {} AS status,
                    CASE WHEN EXISTS (SELECT 1 {checks})
                         THEN (SELECT CASE WHEN count(DISTINCT coalesce(j.before_commit, '')) = 1
                                           THEN max(j.before_commit) END {checks} AND j.effects_ready = 0)
                         ELSE (SELECT base_commit_id FROM proposal_ci_runs
                               WHERE proposal_id = ?1 AND commit_id = ?2) END AS base_commit_id
         ) WHERE status IS NOT NULL",
        run_status_sql("?1", "?2", "?3"),
        checks = counted_checks("?1", "?2", "?3"),
    );
    let values = [proposal.into(), commit.into(), local.into()];
    RecordedRun::find_by_statement(statement(sql, values))
        .one(db)
        .await
}

/// The incremental events of the check of proposal `#number` of `project` at `commit` until it
/// ends, or until `user` may no longer read the project; the caller has checked that they may now.
/// Who may not see the output gets only the status. A move of the project changes nothing, whatever is at its path then.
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
    let events = follow_run(state, user, project, Followed::Proposal(proposal), commit).await?;
    Ok(events.map(treat::stream::StreamEvent::new))
}

/// The kinds of runs that [`follow_run`] follows.
pub(crate) enum Followed {
    Proposal(ProposalId),
    /// A scratch run, by its job.
    Scratch(i64),
}

impl Followed {
    async fn read(
        &self,
        state: &AppState,
        project: &ProjectId,
        commit: &str,
    ) -> Result<Option<(CheckRun, Option<BuildGraph>)>, DbErr> {
        match self {
            Self::Proposal(proposal) => read_run_with_graph(state, proposal, commit).await,
            Self::Scratch(job) => read_scratch_run(&state.db, project, *job).await,
        }
    }

    /// The live output of the run at `commit`, while it runs. See [`live_updates`].
    fn subscribe(
        &self,
        state: &AppState,
        commit: &str,
    ) -> Option<tokio::sync::watch::Receiver<Arc<LiveRunState>>> {
        match self {
            Self::Proposal(proposal) => subscribe_live(state, proposal.as_str(), commit),
            Self::Scratch(job) => subscribe_live(state, &super::ci_scratch::live_key(*job), commit),
        }
    }
}

/// The live output of the run `key` at `commit`, here or on a remote runner.
pub(super) fn subscribe_live(
    state: &AppState,
    key: &str,
    commit: &str,
) -> Option<tokio::sync::watch::Receiver<Arc<LiveRunState>>> {
    let local = state.ci.as_ref().and_then(|runner| {
        let live = runner.live.lock();
        let job = live.as_ref()?;
        // One without a sender is over, and its row is about to say how it ended.
        let open = job.updates.has_changed().is_ok();
        (open && job.proposal == key && job.commit == commit).then(|| job.updates.clone())
    });
    local.or_else(|| state.runner_hub.subscribe_live(key, commit))
}

/// The events of the run `run` at `commit`, as [`follow`] gives them.
pub(crate) async fn follow_run(
    state: &AppState,
    user: &UserId,
    project: &ProjectId,
    run: Followed,
    commit: &str,
) -> treat::Result<impl futures::Stream<Item = CheckStreamEvent> + use<>> {
    use futures::StreamExt as _;
    let (mut initial, mut initial_graph) = run
        .read(state, project, commit)
        .await?
        .ok_or_else(treat::not_found)?;
    let audience = OutputAudience::of(state, project, commit)
        .await
        .map_err(treat::IntoError::into_error)?;
    let initial_live = run.subscribe(state, commit);
    // As its source tells it, which may be less than the page gets.
    let mut identity = initial.identity();
    if let Some(rx) = &initial_live {
        let current = rx.borrow().clone();
        identity = current.run.identity();
        initial = current.run.clone().with_job_of(initial);
        initial_graph = current.graph.clone();
    }
    let refusal = audience.refusal(&state.db, Some(user)).await;
    if let Some(refusal) = refusal.map_err(treat::IntoError::into_error)? {
        initial.hide_output(refusal);
        initial_graph = None;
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
        run,
        commit.to_owned(),
        audience,
    );
    let rest = futures::stream::unfold(
        pending.then_some((target, initial_live, identity, prev_log, prev_graph)),
        |next| async move {
            let (target, mut live, before, mut prev_log, mut prev_graph) = next?;
            let (state, user, project, followed, commit, audience) = &target;
            // Once the sender is gone, the row says how the run ended.
            if let Some(rx) = live.as_mut()
                && rx.changed().await.is_err()
            {
                live = None;
            }
            let (mut run, mut graph) = if let Some(rx) = live.as_mut() {
                let current = rx.borrow_and_update().clone();
                (current.run.clone(), current.graph.clone())
            } else {
                loop {
                    live = followed.subscribe(state, commit);
                    if let Some(rx) = live.as_mut() {
                        let current = rx.borrow_and_update().clone();
                        break (current.run.clone(), current.graph.clone());
                    }
                    let (current, current_graph) =
                        followed.read(state, project, commit).await.ok()??;
                    // A runner that is lost gives its job back to the queue.
                    if !current.pending() || current.status != before.0 {
                        break (current, current_graph);
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            };
            if !access::may_read(&state.db, user, project).await.ok()? {
                return None;
            }
            // The page shows the status, the system and the runner of its last snapshot.
            let identity = run.identity();
            let changed = identity != before;
            if run.pending()
                && changed
                && let Some((job, _)) = followed.read(state, project, commit).await.ok()?
            {
                run = run.with_job_of(job);
            }
            if let Some(refusal) = audience.refusal(&state.db, Some(user)).await.ok()? {
                run.hide_output(refusal);
                graph = None;
            }
            let event = if !run.pending() || changed {
                prev_log = run.log.clone();
                prev_graph = graph.clone();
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
                .then_some((target, live, identity, prev_log, prev_graph));
            Some((event, next))
        },
    );
    Ok(futures::stream::once(async { first }).chain(rest))
}

#[treat::schema]
pub struct RunProposalCheckForm {
    pub path: String,
    #[check(min(1))]
    pub number: i32,
    pub commit: String,
    pub group: String,
    /// The [`PrivateInputs::withheld`] that the page showed, one per line. Running the check allows them
    /// for this commit, so they have to be the ones that it would allow.
    pub private_inputs: String,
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
    let local = state.ci.is_some();
    let systems = super::ci_runners::check_systems(&state.db, &project_id, local)
        .await
        .map_err(ApiError::from)?;
    if systems.is_empty() {
        return Err(
            ApiError::bad_request("ci_disabled", "No CI runner takes this project's jobs").into(),
        );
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
    require_ci_output(state, Some(&user.id), &project_id, &form.commit).await?;
    let withheld = withheld_inputs(state, &project_id, &form.commit).await?;
    // A browser sends line breaks as CRLF.
    if !form.private_inputs.lines().eq(&withheld.names) {
        return Err(ApiError::conflict(
            "stale_state",
            "The private inputs that this check would allow changed. Refresh the proposal and look at \
             them again.",
        )
        .into());
    }
    let base = detail.proposal.base_commit_id.clone().ok_or_else(|| {
        ApiError::conflict(
            "target_missing",
            "The proposal's target bookmark is unavailable",
        )
    })?;
    let proposal = &detail.proposal.id;
    // Two at once must not both find that nothing runs.
    let txn = state
        .db
        .begin_with_options(super::ci_effects::immediate())
        .await
        .map_err(ApiError::from)?;
    let run = recorded_run(&txn, proposal, &form.commit, local)
        .await
        .map_err(ApiError::from)?;
    if run.is_some_and(|run| matches!(run.status, CheckStatus::Queued | CheckStatus::Running)) {
        return Err(ApiError::conflict(
            "ci_busy",
            "The checks of this commit are queued or running already",
        )
        .into());
    }
    let run = automation::ProposalRun {
        project: &project_id,
        proposal,
        number: form.number,
        commit: &form.commit,
        base: &base,
        key: format!("manual:{proposal}:{}:{}", form.commit, now_millis()),
    };
    if !withheld.names.is_empty() {
        ci_shelter_pins::approve_inputs(&txn, &project_id, &form.commit, &user.id, &withheld)
            .await?;
        automation::evaluate_again(&txn, &project_id, &form.commit, form.number, local)
            .await
            .map_err(ApiError::from)?;
    }
    automation::queue_checks(&txn, &run, local)
        .await
        .map_err(ApiError::from)?;
    txn.commit().await.map_err(ApiError::from)?;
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

/// Opens the live output of the run of `proposal` at `commit`, the only one of this server. A
/// scratch run has the key of its job in place of a proposal ([`super::ci_scratch::live_key`]).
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

/// Runs the checks of the proposal job `job` on this server, streaming their output.
pub(super) async fn run(
    state: &AppState,
    runner: &Runner,
    job: &automation::Job,
) -> anyhow::Result<automation::Outcome> {
    let start = Instant::now();
    let proposal = job
        .proposal_id
        .as_deref()
        .context("Missing proposal of a check")?;
    let updates = live_updates(runner, proposal.to_owned(), &job.commit_id);
    // Without the updates' sender, who follows the run waits for what is stored.
    let result = run_isolated(
        state,
        runner,
        proposal,
        &job.commit_id,
        Some(job.id),
        &updates,
    )
    .await;
    *runner.live.lock() = None;
    let (status, log, report, build_graph) = result?;
    let mut outcome = automation::Outcome::without_manifest(status, log);
    outcome.build_graph = build_graph;
    outcome.report = report;
    outcome.elapsed_ms = i32::try_from(start.elapsed().as_millis()).ok();
    Ok(outcome)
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

/// Shows the output of the proposal job `job`, which has just ended, as that of its commit. What
/// passed doesn't replace the output of another system where the checks failed.
pub(super) async fn show_checks(
    db: &impl ConnectionTrait,
    job: &automation::Job,
    passed: bool,
    report: Option<String>,
    elapsed_ms: Option<i32>,
) -> Result<(), DbErr> {
    #[derive(FromQueryResult)]
    struct Failed {
        id: i64,
        shown: bool,
    }
    let proposal = job.proposal_id.as_deref().unwrap_or_default();
    let mut failed = None;
    if passed {
        failed = Failed::find_by_statement(statement(
            "SELECT j.id, EXISTS (
                 SELECT 1 FROM proposal_ci_runs p
                 WHERE p.proposal_id = j.proposal_id AND p.commit_id = j.commit_id
                   AND p.target_system = j.target_system AND p.status = j.status) AS shown
             FROM sandbox_jobs j
             WHERE j.kind = 'proposal' AND j.proposal_id = ?1 AND j.commit_id = ?2
               AND j.target_system <> ?3 AND j.effects_ready = 0 AND j.status IN ('failed', 'timed_out', 'error')
               AND j.id = (SELECT max(o.id) FROM sandbox_jobs o
                           WHERE o.kind = 'proposal' AND o.proposal_id = ?1 AND o.commit_id = ?2
                             AND o.target_system = j.target_system)
             ORDER BY shown DESC, j.id LIMIT 1",
            [
                proposal.into(),
                job.commit_id.as_str().into(),
                job.target_system.as_str().into(),
            ],
        ))
        .one(db)
        .await?;
    }
    let (id, report, elapsed_ms) = match failed {
        Some(failed) if failed.shown => return Ok(()),
        Some(failed) => (failed.id, None, None),
        None => (job.id, report, elapsed_ms),
    };
    db.execute_raw(statement(
        "INSERT INTO proposal_ci_runs
             (proposal_id, commit_id, base_commit_id, target_system, runner_id, status, log,
              build_graph, report, elapsed_ms)
         SELECT proposal_id, commit_id, before_commit, target_system, runner_id, status,
                coalesce(log, ''), build_graph, ?, ?
         FROM sandbox_jobs WHERE id = ?
         ON CONFLICT (proposal_id, commit_id) DO UPDATE SET
             base_commit_id = excluded.base_commit_id, target_system = excluded.target_system,
             runner_id = excluded.runner_id, status = excluded.status, log = excluded.log,
             build_graph = excluded.build_graph, report = excluded.report,
             elapsed_ms = excluded.elapsed_ms",
        [report.into(), elapsed_ms.into(), id.into()],
    ))
    .await?;
    Ok(())
}

/// Shows why the proposal job `job` ended without a runner, unless another system has something to say.
pub(super) async fn show_abandoned(
    db: &impl ConnectionTrait,
    job: &automation::Job,
    local: bool,
) -> Result<(), DbErr> {
    let others = format!(
        "SELECT 1 {} AND j.effects_ready = 0 LIMIT 1",
        counted_checks("?1", "?2", "?3")
    );
    let proposal = job.proposal_id.as_deref().unwrap_or_default();
    let values = [proposal.into(), job.commit_id.as_str().into(), local.into()];
    if db.query_one_raw(statement(others, values)).await?.is_none() {
        show_checks(db, job, false, None, None).await?;
    }
    Ok(())
}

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
    let guest = guest::start(state, runner, &checkout, job_id, None, CacheAccess::Read).await?;
    let result = check_proposal(state, &guest, &checkout, job_id, updates).await;
    guest.close().await;
    result
}

/// Runs the checks, and builds the packages that the proposal changes to compare their closures
/// with trunk's.
async fn check_proposal(
    state: &AppState,
    guest: &guest::PreparedGuest,
    checkout: &Checkout,
    job_id: Option<i64>,
    updates: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<String>, Option<String>)> {
    let project_id = checkout.project_id();
    let (manifest, failure) = match automation::evaluate(guest).await {
        Ok((manifest, _)) => (Some(manifest), None),
        Err(failure) => (None, Some(failure)),
    };
    let plan = match &manifest {
        Some(manifest) => {
            automation::plan_proposal(
                state,
                &checkout.project,
                &project_id,
                &checkout.commit,
                manifest,
                local_system(),
            )
            .await
        }
        None => BuildPlan::default(),
    };
    let packages: Vec<&str> = plan.packages.iter().map(String::as_str).collect();
    let limit = Duration::from_secs(JobLimits::default().proposal_build_secs);
    let mut result =
        guest::check_and_build(guest, &packages, limit, job_id.is_some(), updates).await;
    let (status, log) = (result.0, &mut result.1);
    if !plan.note.is_empty() {
        let _ = write!(log, "\n\n{}", plan.note);
    }
    if let Some(manifest) = &manifest
        && !packages.is_empty()
        && matches!(status, CheckStatus::Passed | CheckStatus::Failed)
    {
        let recorded = async {
            let snapshots = guest::snapshots(guest, &packages).await?;
            automation::record_proposal_snapshots(
                &checkout.project,
                &checkout.commit,
                &manifest.packages(),
                &snapshots,
            )
            .await
        };
        if let Err(error) = recorded.await {
            let _ = write!(
                log,
                "\n\nThe packages' closures are not compared: {error:#}"
            );
        }
    }
    if matches!(status, CheckStatus::Failed | CheckStatus::TimedOut)
        && let Some(job_id) = job_id
    {
        super::ci_debug::capture_failure_snapshot(
            state,
            job_id,
            &project_id,
            &checkout.commit,
            local_system(),
            guest,
            result.3.as_deref(),
        )
        .await;
    }
    match (&manifest, failure) {
        (Some(manifest), _) => {
            automation::fail_on_eval_errors(manifest, local_system(), &mut result.0, &mut result.1);
        }
        // Nobody knows then whether trunk could be built.
        (None, Some((status, message))) if result.0 == CheckStatus::Passed => {
            result.0 = status;
            let _ = write!(result.1, "\n\nThe checks passed, but: {message}");
        }
        _ => {}
    }
    Ok(result)
}

/// Drops what exceeds [`MAX_LOG_BYTES`] from the start of `log`, before it is stored.
///
/// It doesn't look for the project's secrets: in the log of a job that got none, a mask would only tell
/// whoever wrote its code that they guessed one. Those that get some mask them where they run
/// (`shelter_effects::mask`).
pub(super) fn limit_log(log: &mut String) {
    if log.len() > MAX_LOG_BYTES {
        prefix_tail(log, TRUNCATED);
    }
}

/// Exports `commit` of the proposal's project.
async fn export_proposal(
    state: &AppState,
    proposal: &str,
    commit: &str,
) -> anyhow::Result<Checkout> {
    let project = proposal_project(&state.db, proposal).await?;
    export_source(state, &project, commit).await
}

/// The project of `proposal`.
async fn proposal_project(db: &DatabaseConnection, proposal: &str) -> anyhow::Result<ProjectId> {
    let project = db
        .query_one_raw(statement(
            "SELECT w.project_id FROM proposals p JOIN work_items w ON w.id = p.work_item_id
             WHERE p.id = ?",
            [proposal.into()],
        ))
        .await?
        .context("The proposal no longer exists")?
        .try_get_by_index(0)?;
    Ok(project)
}

/// The files of a commit in a temporary directory.
pub(super) struct Checkout {
    dir: Arc<tempfile::TempDir>,
    pub(super) commit: String,
    /// The project the commit was read from. Everything a job reads or writes for its project goes
    /// through this: another project may take the path while the job runs.
    pub(super) project: Arc<Project>,
}

impl Checkout {
    pub(super) fn source(&self) -> PathBuf {
        self.dir.path().join("source")
    }

    pub(super) fn project_id(&self) -> ProjectId {
        rows::project_id(&self.project)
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
    // Below the runner's scratch directory, which a server empties when it starts.
    let mut dir = tempfile::Builder::new();
    let dir = dir.prefix("shelter-ci-");
    let temp = Arc::new(match &state.ci {
        Some(runner) => dir.tempdir_in(runner.machine.scratch())?,
        None => dir.tempdir()?,
    });
    std::fs::create_dir(temp.path().join("source"))?;
    let id = CommitId::try_from_hex(commit).context("Invalid check commit")?;
    let project = tokio::time::timeout(EXPORT_TIMEOUT, export(state, project, id, temp.clone()))
        .await
        .context("Exporting the selected commit timed out")??;
    Ok(Checkout {
        dir: temp,
        commit: commit.to_owned(),
        project,
    })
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
                            bail!(NO_SUBMODULES)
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
            db.execute_raw(statement(
                "INSERT OR REPLACE INTO proposal_ci_runs (proposal_id, commit_id, status, report)
                 VALUES ('proposal', 'tip', 'failed', ?)",
                [stored.into()],
            ))
            .await
            .unwrap();
            let read = stored_report(&db, "proposal", "tip", &id).await.unwrap();
            assert_eq!(read.as_ref(), expected, "{stored:?}");
            let other = stored_report(&db, "proposal", "tip", "another run").await;
            assert_eq!(other.unwrap(), None, "{stored:?}");
            let head = stored.and_then(CheckReportHead::of);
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
