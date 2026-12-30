//! An advisory CI slot in shelter-server. Playpen runs each check in a disposable VM.

use super::ci_automation::{self as automation, Job, JobVm};
pub(crate) use super::ci_automation::{queue_proposal, queue_trunk};
use super::ci_graph::{BuildGraph, BuildGraphDelta, BuildGraphHead};
use super::ci_manifest::Manifest;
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
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use shelter_effects::checkout;
use shelter_proto::runner::{BuildPlan, JobLimits, RunnerJobStatus, SITE_FILE};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::db::write_txn;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Project;
use crate::server::projects::can_maintain;
use crate::server::proposals::rows;
use crate::server::query::{column, statement};
use crate::server::repo::archive::commit_mtime;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::job;
use crate::server::storage::now_millis;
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

    use shelter_proto::runner::{ReproOutcome, ScipBuild, SiteBuild, SiteExport};

    use super::{CacheAccess, CheckStatus, Checked, CiOptions, RunUpdates, Runner};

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

    pub(crate) async fn export_site(guest: &PreparedGuest, _: &SiteBuild, _: &Path) -> SiteExport {
        match *guest {}
    }

    pub(crate) async fn check(
        guest: &PreparedGuest,
        _: &[&str],
        _: bool,
        _: Option<Duration>,
        _: Option<&RunUpdates>,
    ) -> Checked {
        match *guest {}
    }

    pub(crate) struct DebugSnapshotMeta {
        pub build_dirs: Vec<String>,
        pub size_bytes: u64,
        pub image_id: String,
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
    ) -> anyhow::Result<()> {
        match *guest {}
    }

    pub(crate) async fn capture_debug_snapshot(
        guest: &PreparedGuest,
        _: &Path,
        _: u64,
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
        _: Duration,
        _: u64,
    ) -> Result<AttrEvaluation, (CheckStatus, String)> {
        match *guest {}
    }

    pub(crate) struct OptionOrigins {
        pub option: Vec<String>,
        pub option_type: Option<String>,
        pub value: Result<String, String>,
        pub definitions: Vec<OptionDefinition>,
        pub omitted: usize,
        pub timed_out: bool,
        pub duration_ms: u64,
    }

    pub(crate) struct OptionDefinition {
        pub file: Option<String>,
        pub line: Option<u64>,
        pub priority: Option<i64>,
        pub is_default: bool,
        pub won: bool,
        pub value: Result<String, String>,
    }

    pub(crate) async fn option_origins(
        guest: &PreparedGuest,
        _: &str,
        _: &[String],
        _: Duration,
    ) -> Result<OptionOrigins, (CheckStatus, String)> {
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

/// What the flake checks and builds of a VM gave.
pub(crate) struct Checked {
    pub(crate) status: CheckStatus,
    pub(crate) log: String,
    /// The JSON of a [`CheckReport`].
    pub(crate) report: Option<String>,
    /// The JSON of a [`BuildGraph`].
    pub(crate) graph: Option<String>,
}

pub(super) type RunUpdates = tokio::sync::watch::Sender<Arc<LiveRunState>>;

struct LiveCheck {
    proposal: String,
    commit: String,
    updates: tokio::sync::watch::Receiver<Arc<LiveRunState>>,
}

#[treat::schema(rename_all = "snake_case")]
#[shelter_macros::stored_enum]
pub enum CheckStatus {
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Error,
}

impl From<RunnerJobStatus> for CheckStatus {
    fn from(status: RunnerJobStatus) -> Self {
        match status {
            RunnerJobStatus::Passed => Self::Passed,
            RunnerJobStatus::Failed => Self::Failed,
            RunnerJobStatus::TimedOut => Self::TimedOut,
            RunnerJobStatus::Error | RunnerJobStatus::Cancelled => Self::Error,
        }
    }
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

impl CheckStreamEvent {
    fn snapshot(run: CheckRun, graph: Option<BuildGraph>) -> Self {
        Self {
            snapshot: Some(run),
            snapshot_graph: graph,
            log_append: None,
            log_reset: None,
            graph_delta: None,
        }
    }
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

impl StoredRun {
    fn with_graph(self) -> (CheckRun, Option<BuildGraph>) {
        let graph = self.build_graph.as_deref();
        let graph = graph.and_then(|json| BuildGraph::parse(json).ok());
        (self.into(), graph)
    }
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
    let can_run = enabled && can_maintain(&state.db, &project.id, viewer.user()).await?;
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
    let has_id = |json: &str| CheckReportHead::of(json).is_some_and(|head| head.id == id);
    stored_output(state, &viewer, &path, number, &commit, "report", has_id)
        .await?
        .and_then(|json| CheckReport::parse(&json).ok())
        .ok_or_else(|| {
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
    let has_id = |json: &str| BuildGraphHead::of(json).is_some_and(|head| head.id == id);
    stored_output(
        state,
        &viewer,
        &path,
        number,
        &commit,
        "build_graph",
        has_id,
    )
    .await?
    .and_then(|json| BuildGraph::parse(&json).ok())
    .ok_or_else(|| ApiError::not_found("graph_not_found", "This run was replaced by a newer one"))
}

/// The JSON in `column` of a check of proposal `#number` at `commit` that `wanted` accepts.
async fn stored_output(
    state: &AppState,
    viewer: &SignedIn,
    path: &str,
    number: i64,
    commit: &str,
    column: &str,
    wanted: impl Fn(&str) -> bool,
) -> ApiResult<Option<String>> {
    let user = &viewer.user().id;
    let project = access::readable(&state.db, user, path).await?;
    require_ci_output(state, Some(user), &project.id, commit).await?;
    let Some(proposal) = proposal_id(&state.db, &project.id, number).await? else {
        return Ok(None);
    };
    // One at a time: a commit can have many runs, and each of these is up to 256 KiB.
    let sql = format!(
        "SELECT id, {column} FROM sandbox_jobs
         WHERE kind = 'proposal' AND proposal_id = ? AND commit_id = ? AND id < ? AND {column} IS NOT NULL
         ORDER BY id DESC LIMIT 1"
    );
    let mut before = i64::MAX;
    loop {
        let values = [proposal.as_str().into(), commit.into(), before.into()];
        let Some(row) = state.db.query_one_raw(statement(&sql, values)).await? else {
            return Ok(None);
        };
        let json: String = row.try_get_by_index(1)?;
        if wanted(&json) {
            return Ok(Some(json));
        }
        before = row.try_get_by_index(0)?;
    }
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
        format!(
            "SELECT j.target_system, j.status, j.effects_ready AS no_runner,
                    {RUNNER_NAME} AS runner_name
             FROM sandbox_jobs j LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.proposal_id = ? AND j.commit_id = ? AND j.kind = 'proposal'
             ORDER BY j.id DESC"
        ),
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

/// SQL for the name of the runner `r` of the job `j`, if it started.
const RUNNER_NAME: &str = "coalesce(r.name, CASE WHEN j.runner_id IS NULL AND j.status <> 'queued'
         AND j.attempt > 0 THEN 'local' END)";

/// SQL for which job `j` stands for the checks on all systems, the least one first. The status and the output
/// that a page shows are of the same one.
const RUN_ORDER: &str =
    "CASE j.status WHEN 'running' THEN 0 WHEN 'queued' THEN 1 WHEN 'failed' THEN 2
                                       WHEN 'timed_out' THEN 3 WHEN 'passed' THEN 5 ELSE 4 END";

/// The checks of `commit` on all systems together: until they are over, one that runs or waits, whose live
/// output comes from elsewhere. Then the last one that failed, or without that the last one.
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
    let row = StoredRun::find_by_statement(statement(
        format!(
            "SELECT j.status, CASE WHEN ?4 THEN '' ELSE coalesce(j.log, '') END AS log,
                    iif(?4, NULL, j.elapsed_ms) AS elapsed_ms, iif(?4, NULL, j.report) AS report,
                    iif(?4, NULL, j.build_graph) AS build_graph, j.target_system,
                    {RUNNER_NAME} AS runner_name, j.id AS job_id
             FROM (SELECT j.* {}) j LEFT JOIN ci_runners r ON r.id = j.runner_id
             ORDER BY j.effects_ready, {RUN_ORDER}, j.finished_at DESC, j.id DESC LIMIT 1",
            counted_checks("?1", "?2", "?3")
        ),
        [
            proposal.as_str().into(),
            commit.into(),
            local.into(),
            pending.into(),
        ],
    ))
    .one(&state.db)
    .await?;
    Ok(row.map(|mut stored| {
        stored.status = status;
        stored.with_graph()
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
        format!(
            "SELECT iif(j.status = 'superseded', 'error', j.status) AS status,
                    CASE j.status WHEN 'superseded' THEN 'A newer run replaced this one before it started.'
                                  ELSE coalesce(j.log, '') END AS log,
                    NULL AS elapsed_ms, NULL AS report, j.build_graph, j.target_system,
                    {RUNNER_NAME} AS runner_name, j.id AS job_id
             FROM sandbox_jobs j LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.id = ? AND j.project_id = ? AND j.kind = 'scratch'"
        ),
        [job.into(), project.as_str().into()],
    ))
    .one(db)
    .await?;
    Ok(row.map(StoredRun::with_graph))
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
/// each passed. A system whose last runner is gone only counts if there is no other. The page, the merge
/// gate and the merge of lockfile updates all go by this. The arguments are those of [`counted_checks`].
///
/// `effects_ready` marks a job that ended because its last runner was gone.
pub(crate) fn run_status_sql(proposal: &str, commit: &str, local: &str) -> String {
    let checks = counted_checks(proposal, commit, local);
    format!(
        "(SELECT j.status {checks}
          ORDER BY j.effects_ready, {RUN_ORDER} LIMIT 1)"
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
                    (SELECT CASE WHEN count(DISTINCT coalesce(j.before_commit, '')) = 1
                                 THEN max(j.before_commit) END {checks} AND j.effects_ready = 0) AS base_commit_id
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
    let first = CheckStreamEvent::snapshot(initial, initial_graph);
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
                CheckStreamEvent::snapshot(run.clone(), graph)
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
    Ok(start_proposal_check(state, viewer.user(), &form.into_inner()).await?)
}

async fn start_proposal_check(
    state: &AppState,
    user: &user::Model,
    form: &RunProposalCheckForm,
) -> ApiResult<()> {
    let path = access::project_path(state, &user.id, &form.path).await?;
    if is_wiki(path.as_str()) {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "A wiki has no sandbox checks",
        ));
    }
    let project_id = access::readable(&state.db, &user.id, &form.path).await?.id;
    if !can_maintain(&state.db, &project_id, user).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run checks",
        ));
    }
    let detail = crate::server::proposals::service::detail(state, user, &path, form.number).await?;
    let local = state.ci.is_some();
    let systems = super::ci_runners::check_systems(&state.db, &project_id, local).await?;
    if systems.is_empty() {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "No CI runner takes this project's jobs",
        ));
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
        ));
    }
    require_ci_output(state, Some(&user.id), &project_id, &form.commit).await?;
    let withheld = withheld_inputs(state, &project_id, &form.commit).await?;
    // A browser sends line breaks as CRLF.
    if !form.private_inputs.lines().eq(&withheld.names) {
        return Err(ApiError::conflict(
            "stale_state",
            "The private inputs that this check would allow changed. Refresh the proposal and look at \
             them again.",
        ));
    }
    let base = detail.proposal.base_commit_id.clone().ok_or_else(|| {
        ApiError::conflict(
            "target_missing",
            "The proposal's target bookmark is unavailable",
        )
    })?;
    let proposal = &detail.proposal.id;
    // Two at once must not both find that nothing runs.
    let txn = write_txn(&state.db).await?;
    let run = recorded_run(&txn, proposal, &form.commit, local).await?;
    if run.is_some_and(|run| matches!(run.status, CheckStatus::Queued | CheckStatus::Running)) {
        return Err(ApiError::conflict(
            "ci_busy",
            "The checks of this commit are queued or running already",
        ));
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
        automation::evaluate_again(&txn, &project_id, &form.commit, form.number, local).await?;
    }
    automation::queue_checks(&txn, &run, local).await?;
    txn.commit().await?;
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
    column(db, "SELECT id FROM projects", []).await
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
    job: &Job,
) -> anyhow::Result<automation::Outcome> {
    let start = Instant::now();
    let proposal = job
        .proposal_id
        .as_deref()
        .context("Missing proposal of a check")?;
    let updates = live_updates(runner, proposal.to_owned(), &job.commit_id);
    let (commit, access) = (&job.commit_id, CacheAccess::Read);
    let started = JobVm::start(state, runner, job, commit, access, Some(&updates)).await;
    let result = match started {
        Ok(Some(vm)) => {
            let result = check_proposal(state, runner, &vm, job, &updates).await;
            vm.close().await;
            result
        }
        Ok(None) => without_flake(state, job).await,
        Err(error) => Err(error),
    };
    // Without the updates' sender, who follows the run waits for what is stored.
    *runner.live.lock() = None;
    let mut outcome = result?;
    outcome.elapsed_ms = i32::try_from(start.elapsed().as_millis()).ok();
    Ok(outcome)
}

/// The commits of `proposal` whose runs have a report.
pub(crate) async fn reported_commits(
    db: &DatabaseConnection,
    proposal: &ProposalId,
) -> Result<Vec<String>, DbErr> {
    let sql =
        "SELECT DISTINCT commit_id FROM sandbox_jobs WHERE proposal_id = ? AND report IS NOT NULL";
    column(db, sql, [proposal.as_str().into()]).await
}

/// Clears the reports of the runs of `commits`, which keep their status and log.
pub(crate) async fn clear_reports(
    db: &DatabaseConnection,
    proposal: &ProposalId,
    commits: &[String],
) -> Result<(), DbErr> {
    for commit in commits {
        db.execute_raw(statement(
            "UPDATE sandbox_jobs SET report = NULL WHERE proposal_id = ? AND commit_id = ?",
            [proposal.as_str().into(), commit.as_str().into()],
        ))
        .await?;
    }
    Ok(())
}

/// The end of the check `job` of a commit without a flake, which has no site either.
async fn without_flake(state: &AppState, job: &Job) -> anyhow::Result<automation::Outcome> {
    let mut outcome = automation::Outcome::no_flake();
    let id = job.project_id.storage_id();
    let snapshot =
        automation::persist(async || Ok(state.registry.snapshot_by_id(id).await?)).await?;
    let (project, nothing) = (snapshot.project(), Manifest::default());
    let (status, log) = (outcome.status, &mut outcome.log);
    automation::finish_proposal_job(state, project, job, &nothing, status, None, log).await;
    Ok(outcome)
}

/// Runs the checks, and builds the packages that the proposal changes to compare their closures
/// with trunk's, and its site.
async fn check_proposal(
    state: &AppState,
    runner: &Runner,
    vm: &JobVm,
    job: &Job,
    updates: &RunUpdates,
) -> anyhow::Result<automation::Outcome> {
    let (guest, project) = (&vm.guest, &vm.checkout.project);
    let (commit, system) = (&job.commit_id, &*job.target_system);
    let evaluated = automation::evaluate(guest).await;
    let plan = match &evaluated {
        Ok((manifest, _)) => {
            let plan = || automation::plan_proposal(state, project, job, manifest);
            automation::persist(plan).await?
        }
        Err(_) => BuildPlan::default(),
    };
    let packages: Vec<&str> = plan.packages.iter().map(String::as_str).collect();
    let limit = Duration::from_secs(JobLimits::default().proposal_build_secs);
    let mut checked = guest::check(guest, &packages, true, Some(limit), Some(updates)).await;
    if !plan.note.is_empty() {
        let _ = write!(checked.log, "\n\n{}", plan.note);
    }
    if let Ok((manifest, _)) = &evaluated
        && !packages.is_empty()
        && matches!(checked.status, CheckStatus::Passed | CheckStatus::Failed)
    {
        let recorded = async {
            let snapshots = guest::snapshots(guest, &packages).await?;
            let packages = manifest.packages();
            automation::record_proposal_snapshots(project, commit, &packages, &snapshots).await
        };
        if let Err(error) = recorded.await {
            let _ = write!(
                checked.log,
                "\n\nThe packages' closures are not compared: {error:#}"
            );
        }
    }
    super::ci_debug::capture_if_failed(state, job, guest, &checked).await;
    let log = &mut checked.log;
    match evaluated {
        Ok((manifest, _)) => {
            automation::fail_on_eval_errors(&manifest, system, &mut checked.status, log);
            let files = tempfile::Builder::new()
                .prefix("proposal-")
                .tempdir_in(runner.machine.scratch())?;
            let mut site = None;
            if let Some(build) = &plan.site
                && checked.status == CheckStatus::Passed
            {
                let file = files.path().join(SITE_FILE);
                site = Some((guest::export_site(guest, build, &file).await, file));
            }
            let (status, site) = (checked.status, site.as_ref());
            automation::finish_proposal_job(state, project, job, &manifest, status, site, log)
                .await;
        }
        // Nobody knows then whether trunk could be built.
        Err((status, message)) if checked.status == CheckStatus::Passed => {
            checked.status = status;
            let _ = write!(log, "\n\nThe checks passed, but: {message}");
        }
        Err(_) => {}
    }
    Ok(checked.into())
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
        checkout::has_flake(&self.source())
    }

    pub(super) fn has_nix_entrypoint(&self) -> anyhow::Result<bool> {
        checkout::has_nix_entrypoint(&self.source())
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
        .snapshot_by_id(project.storage_id())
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
                checkout::set_mtimes(&source, commit_mtime(&commit))?;
                anyhow::Ok(())
            })
        })
        .await
        .context("The commit export did not complete")??;
    Ok(snapshot.project().clone())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        f.push_new(objects, &[("main", &commit)]).await;
        let id = rows::project_id(&*f.project().await);
        let commit = hex::encode(commit);
        let checkout = export_source(&f.state, &id, &commit).await.unwrap();
        for path in ["", "file", "dir", "dir/run", "dir/link"] {
            let meta = checkout.source().join(path).symlink_metadata().unwrap();
            assert_eq!(meta.mtime(), TIME, "{path:?}");
        }
    }

    /// `std::fs::remove_dir_all` takes stack for each level. A push limits these ([`MAX_TREE_DEPTH`]) to far
    /// fewer than fit.
    #[tokio::test]
    async fn the_deepest_checkout_is_deleted() {
        use crate::tests::fixture::ProjectFixture;
        use crate::tests::objects::Objects;
        use shelter_proto::ids::ObjectKind;
        use shelter_proto::walk::MAX_TREE_DEPTH;

        let f = ProjectFixture::new("alice/deep").await;
        let mut objects = Objects::new();
        let file = objects.raw(ObjectKind::File, b"text");
        let mut tree = objects.tree_entries(&[("100644", "file", &file)]);
        for _ in 0..MAX_TREE_DEPTH {
            tree = objects.tree_entries(&[("40000", "d", &tree)]);
        }
        let commit = objects.commit(1, &[], &tree, "deep");
        f.push_new(objects, &[("main", &commit)]).await;
        let id = rows::project_id(&*f.project().await);
        let checkout = export_source(&f.state, &id, &hex::encode(commit))
            .await
            .unwrap();
        let source = checkout.source();
        let deepest = source.join("d/".repeat(MAX_TREE_DEPTH as usize));
        assert!(deepest.join("file").exists());
        // That of the server's threads, or less.
        let small = std::thread::Builder::new().stack_size(1 << 20);
        small.spawn(move || drop(checkout)).unwrap().join().unwrap();
        assert!(!source.parent().unwrap().exists());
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
        f.push_new(objects, &[("main", &base), ("feature", &second)])
            .await;
        let body = serde_json::json!({ "title": "t", "cuts": [change(2)],
            "source": { "bookmark": "feature" } });
        f.propose(&f.alice, body).await;
        let proposal = f.row(1).await.unwrap().proposal.id;
        let report = async |commit: &[u8]| {
            let commit = hex::encode(commit);
            f.add_check(proposal.as_str(), &commit, None, "passed", Some("{}"))
                .await;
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
        let (status, merged) = f.post(&f.alice, "proposals/1/merge", body).await;
        assert_eq!(status, 200, "{merged}");
        assert_eq!(reported().await, ids(&[&first, &amended]));

        let mut objects = Objects::new();
        let last = objects.commit_files(3, &[&first], "second", &[("a.txt", "e\n")]);
        let moved = vec![update("feature", Some(&amended), Some(&last))];
        f.push(objects, moved).await;
        assert_eq!(reported().await, ids(&[&first]));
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
