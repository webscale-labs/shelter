//! An advisory CI slot in shelter-server. Playpen runs each check in a disposable VM.

use super::ci_automation as automation;
pub(crate) use super::ci_automation::{queue_proposal, queue_trunk};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail, ensure};
use jj_lib::backend::CommitId;
use jj_lib::repo::Repo as _;
use sea_orm::sea_query::StringLen;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, FromQueryResult, Statement, Value,
};
use treat::FailureStatus;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::projects::read_project_header;
use crate::server::reads::{project_path, rpc_error};
use crate::server::storage::ProjectPath;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const RUN_TIMEOUT: Duration = Duration::from_secs(300);
const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SOURCE_BYTES: usize = 64 << 20;
const MAX_SOURCE_ENTRIES: usize = 20_000;
pub(super) const MAX_LOG_BYTES: usize = 64 << 10;

pub(crate) struct Runner {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    runtime: Arc<playpen::Runtime>,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    image: playpen::Image,
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) dependency_cache: std::path::PathBuf,
    pub(super) slot: Arc<tokio::sync::Semaphore>,
    live: parking_lot::Mutex<Option<LiveCheck>>,
}

impl Runner {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn open(vmm: &Path, image: &Path, state_dir: &Path) -> anyhow::Result<Arc<Self>> {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/kvm")
            .context("sandbox CI needs access to /dev/kvm")?;
        let vmm = vmm.canonicalize().context("resolve playpen-vmm")?;
        let meta = vmm.metadata()?;
        ensure!(
            meta.is_file() && meta.permissions().mode() & 0o111 != 0,
            "playpen-vmm must be executable"
        );
        let image = playpen::Image::open(
            image
                .canonicalize()
                .context("resolve the Playpen CI image")?,
        )?;
        std::fs::create_dir_all(state_dir)?;
        let mut config = playpen::RuntimeConfig::new(state_dir.canonicalize()?);
        config.vmm_binary = vmm;
        config.fs_slots = vec![playpen::SlotKind::ReadOnly; 2];
        config.no_jail = false;
        let runtime = playpen::Runtime::new(config).context("initialize Playpen CI runtime")?;
        let dependency_cache = super::ci_dependencies::open_cache(state_dir)?;
        Ok(Arc::new(Self {
            runtime,
            image,
            dependency_cache,
            slot: Arc::new(tokio::sync::Semaphore::new(1)),
            live: parking_lot::Mutex::new(None),
        }))
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) async fn boot_guest(
        &self,
        setup: playpen::SandboxSetup,
    ) -> anyhow::Result<playpen::Sandbox> {
        let mut spec = playpen::SandboxSpec::new(self.image.clone());
        spec.memory_mib = 4096;
        spec.scratch_mib = 16 * 1024;
        self.runtime
            .create(spec, setup)
            .await
            .context("start Playpen VM")
    }

    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    pub(crate) fn open(_: &Path, _: &Path, _: &Path) -> anyhow::Result<Arc<Self>> {
        bail!("sandbox CI requires x86_64 Linux")
    }
}

pub(super) type RunUpdates = tokio::sync::watch::Sender<Arc<CheckRun>>;

struct LiveCheck {
    path: String,
    number: i64,
    commit: String,
    updates: tokio::sync::watch::Receiver<Arc<CheckRun>>,
}

// Runs recorded before candidate identity and structured reports existed stay advisory:
// their base_commit_id is null, so the checks gate treats them as not covering the candidate.
async fn add_missing_columns(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "ALTER TABLE proposal_ci_runs ADD COLUMN base_commit_id TEXT",
    ))
    .await
    .ok();
    db.execute_raw(Statement::from_string(
        DbBackend::Sqlite,
        "ALTER TABLE proposal_ci_runs ADD COLUMN report TEXT",
    ))
    .await
    .ok();
    Ok(())
}

pub(crate) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    add_missing_columns(db).await?;
    db.execute_raw(Statement::from_string(DbBackend::Sqlite,
        "CREATE TABLE IF NOT EXISTS proposal_ci_runs (
             proposal_id TEXT NOT NULL REFERENCES proposals (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             status TEXT NOT NULL CHECK (status IN ('running', 'passed', 'failed', 'timed_out', 'error')),
             log TEXT NOT NULL DEFAULT '',
             elapsed_ms INTEGER,
             base_commit_id TEXT,
             report TEXT,
             PRIMARY KEY (proposal_id, commit_id)
         ) WITHOUT ROWID",
    )).await?;
    // The single active slot is global, not per project. SQLite enforces it across requests.
    db.execute_raw(Statement::from_string(DbBackend::Sqlite,
        "CREATE UNIQUE INDEX IF NOT EXISTS proposal_ci_one_active ON proposal_ci_runs (status) WHERE status = 'running'",
    )).await?;
    automation::sync_schema(db).await?;
    Ok(())
}

pub(crate) async fn mark_interrupted(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(DbBackend::Sqlite,
        "UPDATE proposal_ci_runs SET status = 'error', log = 'The server stopped before this run completed.' WHERE status = 'running'",
    )).await?;
    automation::recover(db).await?;
    Ok(())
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

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckResultStatus {
    Passed,
    Failed,
    Skipped,
    Error,
}

/// One unit a check reported from its `report.json`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    /// The flake check that reported it.
    pub check: String,
    pub name: String,
    pub status: CheckResultStatus,
    pub duration_ms: Option<i64>,
    pub message: Option<String>,
}

/// The structured results of a run, aggregated from each check's `report.json`.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckReport {
    pub results: Vec<CheckResult>,
}

#[treat::schema]
#[derive(Clone)]
pub struct CheckRun {
    pub status: CheckStatus,
    pub log: String,
    pub elapsed_ms: Option<i32>,
    pub report: Option<CheckReport>,
}

impl CheckRun {
    fn running(log: String) -> Self {
        Self {
            status: CheckStatus::Running,
            log,
            elapsed_ms: None,
            report: None,
        }
    }

    fn pending(&self) -> bool {
        matches!(self.status, CheckStatus::Queued | CheckStatus::Running)
    }
}

/// A run as stored, before its report JSON is decoded.
#[derive(Clone, FromQueryResult)]
struct StoredRun {
    status: CheckStatus,
    log: String,
    elapsed_ms: Option<i32>,
    report: Option<String>,
}

impl From<StoredRun> for CheckRun {
    fn from(run: StoredRun) -> Self {
        Self {
            status: run.status,
            log: run.log,
            elapsed_ms: run.elapsed_ms,
            report: run
                .report
                .and_then(|json| parse_report(json.as_bytes()).ok()),
        }
    }
}

/// A run of one candidate: the trunk base it was exported on, and its status.
#[derive(Clone, FromQueryResult)]
pub(crate) struct RecordedRun {
    pub base_commit_id: Option<String>,
    pub status: CheckStatus,
}

pub(super) const MAX_REPORT_BYTES: usize = 64 << 10;
const MAX_RESULTS: usize = 256;

/// Validates a guest-collected report. Malformed bounds fail the run, never pass it.
fn parse_report(bytes: &[u8]) -> anyhow::Result<CheckReport> {
    ensure!(bytes.len() <= MAX_REPORT_BYTES, "check report is too large");
    let mut report: CheckReport = serde_json::from_slice(bytes)
        .map_err(|error| anyhow::anyhow!("invalid check report: {error}"))?;
    ensure!(
        report.results.len() <= MAX_RESULTS,
        "check report has more than {MAX_RESULTS} results"
    );
    for result in &mut report.results {
        ensure!(
            result.check.len() <= 256 && result.name.len() <= 256,
            "check report has an overlong name"
        );
        if let Some(message) = result.message.as_mut() {
            ensure!(message.len() <= 4096, "check report message is too long");
        }
        result.duration_ms = result.duration_ms.map(|ms| ms.clamp(0, 86_400_000));
    }
    Ok(report)
}

#[treat::schema]
pub struct ProposalCheck {
    pub enabled: bool,
    pub can_run: bool,
    pub run: Option<CheckRun>,
}

#[treat::rpc]
pub async fn proposal_check(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    number: i64,
    commit: String,
) -> treat::Result<ProposalCheck> {
    let enabled = state.ci.is_some();
    let can_run = enabled
        && read_project_header(&state.db, viewer.0.0.user(), &path)
            .await?
            .is_some_and(|header| header.can_maintain);
    let run = read_run(state, &path, number, &commit).await?;
    Ok(ProposalCheck {
        enabled,
        can_run,
        run,
    })
}

async fn read_run(
    state: &AppState,
    path: &str,
    number: i64,
    commit: &str,
) -> Result<Option<CheckRun>, DbErr> {
    StoredRun::find_by_statement(sql(
        "WITH target AS (
             SELECT p.id FROM proposals p JOIN work_items w ON w.id = p.work_item_id
             JOIN projects j ON j.id = w.project_id WHERE j.path = ?1 AND w.scoped_id = ?2
         )
         SELECT c.status, c.log, c.elapsed_ms, c.report FROM proposal_ci_runs c
         JOIN target t ON t.id = c.proposal_id WHERE c.commit_id = ?3 AND c.status = 'running'
         UNION ALL
         SELECT 'queued', '', NULL, NULL FROM sandbox_jobs s JOIN target t ON t.id = s.proposal_id
         WHERE s.commit_id = ?3 AND s.status IN ('queued', 'running') AND ?4
         UNION ALL
         SELECT c.status, c.log, c.elapsed_ms, c.report FROM proposal_ci_runs c
         JOIN target t ON t.id = c.proposal_id WHERE c.commit_id = ?3
         UNION ALL
         SELECT s.status, coalesce(s.log, ''), NULL, NULL FROM sandbox_jobs s JOIN target t ON t.id = s.proposal_id
         WHERE s.commit_id = ?3 AND s.status = 'error'
         LIMIT 1",
        [path.into(), number.into(), commit.into(), state.ci.is_some().into()],
    ))
    .one(&state.db)
    .await
    .map(|row| row.map(CheckRun::from))
}

/// The recorded run of `proposal`'s commit `commit`, for the checks gate.
pub(crate) async fn recorded_run(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
) -> Result<Option<RecordedRun>, DbErr> {
    RecordedRun::find_by_statement(sql(
        "SELECT base_commit_id, status FROM proposal_ci_runs
         WHERE proposal_id = ? AND commit_id = ? AND status != 'running'",
        [proposal.into(), commit.into()],
    ))
    .one(db)
    .await
}

pub(crate) async fn follow(
    state: &AppState,
    path: &str,
    number: i64,
    commit: &str,
) -> treat::Result<impl futures::Stream<Item = treat::stream::StreamEvent<CheckRun>> + use<>> {
    use futures::StreamExt as _;
    let initial = read_run(state, path, number, commit)
        .await?
        .ok_or_else(|| {
            treat::Error::public("Sandbox check not found").with_status(FailureStatus::NOT_FOUND)
        })?;
    let pending = initial.pending();
    let target = (state.clone(), path.to_owned(), number, commit.to_owned());
    type Receiver = tokio::sync::watch::Receiver<Arc<CheckRun>>;
    let rest = futures::stream::unfold(
        pending.then_some((target, None::<Receiver>)),
        |next| async move {
            let (target, mut live) = next?;
            let (state, path, number, commit) = &target;
            let run = if let Some(rx) = live.as_mut() {
                rx.changed().await.ok()?;
                rx.borrow_and_update().as_ref().clone()
            } else {
                loop {
                    live = state.ci.as_ref().and_then(|runner| {
                        runner
                            .live
                            .lock()
                            .as_ref()
                            .filter(|job| {
                                job.path == *path && job.number == *number && job.commit == *commit
                            })
                            .map(|job| job.updates.clone())
                    });
                    if let Some(rx) = live.as_mut() {
                        break rx.borrow_and_update().as_ref().clone();
                    }
                    let current = read_run(state, path, *number, commit).await.ok()??;
                    if !current.pending() {
                        break current;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            };
            let next = run.pending().then_some((target, live));
            Some((treat::stream::StreamEvent::new(run), next))
        },
    );
    Ok(futures::stream::once(async { treat::stream::StreamEvent::new(initial) }).chain(rest))
}

#[treat::schema]
pub struct RunProposalCheckForm {
    pub path: String,
    pub number: i64,
    pub commit: String,
    pub group: String,
}

#[treat::rpc(browser)]
pub async fn run_proposal_check(
    state: &AppState,
    viewer: Extract<SignedIn>,
    form: ValidatedForm<RunProposalCheckForm>,
) -> ActionResult<()> {
    let runner = state
        .ci
        .clone()
        .ok_or_else(|| treat::Error::public("Sandbox CI is not enabled"))?;
    let form = form.into_inner();
    let path = project_path(&form.path).map_err(rpc_error)?;
    let user = viewer.0.0.user();
    let can_maintain = read_project_header(&state.db, user, &form.path)
        .await
        .map_err(treat::Error::from)?
        .is_some_and(|header| header.can_maintain);
    if !can_maintain {
        return Err(
            treat::Error::public("Only project maintainers can run checks")
                .with_status(FailureStatus::FORBIDDEN)
                .into(),
        );
    }
    let number = i32::try_from(form.number)
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| treat::Error::public("Invalid proposal number"))?;
    let detail = crate::server::proposals::service::detail(state, user, &path, number)
        .await
        .map_err(rpc_error)?;
    let is_current = detail.groups.iter().any(|group| {
        group.id == form.group
            && group.gates.is_some()
            && group.tip_commit_id.as_deref() == Some(&form.commit)
    });
    if !is_current {
        return Err(treat::Error::public(
            "The check target changed. Refresh the proposal and try again.",
        )
        .with_status(FailureStatus::CONFLICT)
        .into());
    }
    let base = detail.proposal.base_commit_id.clone().ok_or_else(|| {
        treat::Error::public("The proposal's target bookmark is unavailable")
            .with_status(FailureStatus::CONFLICT)
    })?;
    let permit = runner
        .slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| busy())?;
    if !claim(&state.db, &detail.proposal.id, &form.commit, &base)
        .await
        .map_err(treat::Error::from)?
    {
        return Err(busy().into());
    }
    let state = state.clone();
    let updates = live_updates(&runner, form.path, form.number, &form.commit);
    tokio::spawn(async move {
        let _permit = permit;
        run(
            state,
            runner,
            path,
            detail.proposal.id,
            form.commit,
            updates,
        )
        .await;
    });
    Ok(())
}

pub(super) fn live_updates(runner: &Runner, path: String, number: i64, commit: &str) -> RunUpdates {
    let (updates, receive) =
        tokio::sync::watch::channel(Arc::new(CheckRun::running(String::new())));
    *runner.live.lock() = Some(LiveCheck {
        path,
        number,
        commit: commit.to_owned(),
        updates: receive,
    });
    updates
}

fn busy() -> treat::Error {
    treat::Error::public("A sandbox check is already running on this server")
        .with_status(FailureStatus::CONFLICT)
}

pub(super) fn sql<const N: usize>(query: &str, values: [Value; N]) -> Statement {
    Statement::from_sql_and_values(DbBackend::Sqlite, query, values)
}

pub(super) async fn claim(
    db: &DatabaseConnection,
    proposal: &str,
    commit: &str,
    base: &str,
) -> Result<bool, DbErr> {
    let result = db.execute_raw(sql(
        "INSERT INTO proposal_ci_runs (proposal_id, commit_id, base_commit_id, status)
         SELECT ?, ?, ?, 'running' WHERE NOT EXISTS (SELECT 1 FROM proposal_ci_runs WHERE status = 'running')
         ON CONFLICT (proposal_id, commit_id) DO UPDATE SET status = 'running', log = '', elapsed_ms = NULL, base_commit_id = ?",
        [proposal.into(), commit.into(), base.into(), base.into()],
    )).await?;
    Ok(result.rows_affected() == 1)
}

pub(super) async fn run(
    state: AppState,
    runner: Arc<Runner>,
    path: ProjectPath,
    proposal: String,
    commit: String,
    updates: RunUpdates,
) -> CheckStatus {
    let start = Instant::now();
    let (status, log, report) = match run_isolated(&state, &runner, &path, &commit, &updates).await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%path, %proposal, %commit, error = %format!("{error:#}"), "sandbox CI could not run");
            (CheckStatus::Error, error.to_string(), None)
        }
    };
    let elapsed = i32::try_from(start.elapsed().as_millis()).unwrap_or(i32::MAX);
    let encoded = report
        .as_ref()
        .and_then(|report| match serde_json::to_string(report) {
            Ok(json) if json.len() <= MAX_REPORT_BYTES => Some(json),
            Ok(_) => {
                tracing::error!("sandbox check report exceeds {MAX_REPORT_BYTES} bytes");
                None
            }
            Err(error) => {
                tracing::error!(%error, "failed to encode sandbox check report");
                None
            }
        });
    if let Err(error) = state
        .db
        .execute_raw(sql(
            "UPDATE proposal_ci_runs SET status = ?, log = ?, elapsed_ms = ?, report = ?
         WHERE proposal_id = ? AND commit_id = ? AND status = 'running'",
            [
                sea_orm::ActiveEnum::to_value(&status).into(),
                log.as_str().into(),
                elapsed.into(),
                encoded.into(),
                proposal.into(),
                commit.into(),
            ],
        ))
        .await
    {
        tracing::error!(%error, "failed to persist sandbox check result");
    }
    updates.send_replace(Arc::new(CheckRun {
        status,
        log,
        elapsed_ms: Some(elapsed),
        report,
    }));
    *runner.live.lock() = None;
    status
}

/// Where `shelter-ci-check` leaves its aggregated `report.json` inside the guest.
const REPORT_PATH: &str = "/tmp/shelter-ci-report.json";

async fn run_isolated(
    state: &AppState,
    runner: &Runner,
    path: &ProjectPath,
    commit: &str,
    updates: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<CheckReport>)> {
    let source = export_source(state, path, commit).await?;
    updates.send_replace(Arc::new(CheckRun::running(
        "Preparing locked dependencies…".into(),
    )));
    run_guest(runner, &source.path().join("source"), updates).await
}

pub(super) async fn export_source(
    state: &AppState,
    path: &ProjectPath,
    commit: &str,
) -> anyhow::Result<Arc<tempfile::TempDir>> {
    let temp = Arc::new(tempfile::Builder::new().prefix("shelter-ci-").tempdir()?);
    std::fs::create_dir(temp.path().join("source"))?;
    let id = CommitId::try_from_hex(commit).context("Invalid check commit")?;
    tokio::time::timeout(EXPORT_TIMEOUT, export(state, path, id, temp.clone()))
        .await
        .context("Exporting the selected commit timed out")??;
    Ok(temp)
}

async fn export(
    state: &AppState,
    path: &ProjectPath,
    id: CommitId,
    temp: Arc<tempfile::TempDir>,
) -> anyhow::Result<()> {
    let snapshot = state
        .registry
        .snapshot(path, None)
        .await
        .context("Could not open the project")?;
    snapshot
        .with_repo(move |repo| {
            futures::executor::block_on(async {
                let source = temp.path().join("source");
                use crate::server::repo::backend::ShelterBackend;
                use jj_lib::backend::TreeValue;
                #[cfg(unix)]
                use std::os::unix::fs::{PermissionsExt as _, symlink};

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
                for (index, (path, value)) in commit.tree().entries().enumerate() {
                    crate::server::repo::job::check()?;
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
                            use std::io::Write as _;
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
                Ok(())
            })
        })
        .await
        .context("The commit export did not complete")?
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) struct PreparedGuest {
    pub(super) vm: playpen::Sandbox,
    dependencies: super::ci_dependencies::Dependencies,
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
impl PreparedGuest {
    pub(super) async fn kill(self) {
        self.vm.kill().await;
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) async fn start_guest(runner: &Runner, source: &Path) -> anyhow::Result<PreparedGuest> {
    use super::ci_dependencies::Dependencies;
    let dependencies = Dependencies::for_source(runner, source).await?;
    // Unlike the fetch VMs, this guest has no network backend, including during evaluation.
    let setup = playpen::SandboxSetup::default()
        .mount(playpen::Mount::ro(source, "/source"))
        .mount(playpen::Mount::ro(dependencies.path(), "/dependencies"));
    let vm = runner.boot_guest(setup).await?;
    if let Err(error) = dependencies.import_sources(&vm).await {
        vm.kill().await;
        return Err(error);
    }
    Ok(PreparedGuest { vm, dependencies })
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
async fn run_guest(
    runner: &Runner,
    source: &Path,
    updates: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<CheckReport>)> {
    let vm = start_guest(runner, source).await?;
    let result = check_guest(runner, &vm, &[], Some(updates)).await;
    vm.kill().await;
    Ok(result)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) async fn check_guest(
    runner: &Runner,
    guest: &PreparedGuest,
    packages: &[&str],
    updates: Option<&RunUpdates>,
) -> (CheckStatus, String, Option<CheckReport>) {
    let mut tail = VecDeque::new();
    let mut truncated = false;
    if let Some(updates) = updates {
        updates.send_replace(Arc::new(CheckRun::running(
            "Preparing the build dependency closure…".into(),
        )));
    }
    let preparation = match guest
        .dependencies
        .import_build_inputs(runner, &guest.vm, packages)
        .await
    {
        Ok(message) => message,
        Err(error) => {
            let diagnostic: String = format!("{error:#}").chars().take(1_000).collect();
            format!(
                "Build dependency preparation failed; trying the build offline.\n{diagnostic}\n"
            )
        }
    };
    if let Some(updates) = updates
        && !preparation.is_empty()
    {
        updates.send_replace(Arc::new(CheckRun::running(preparation.clone())));
    }
    let result = tokio::time::timeout(RUN_TIMEOUT, async {
        let argv = std::iter::once("/bin/shelter-ci-check").chain(packages.iter().copied());
        let mut process = guest.vm.exec(argv, playpen::ExecOptions::default()).await?;
        let mut dirty = false;
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let record = tokio::select! {
                _ = interval.tick(), if dirty && updates.is_some() => {
                    if let Some(updates) = updates {
                        updates.send_replace(Arc::new(CheckRun::running(render_log(&mut tail, truncated))));
                    }
                    dirty = false;
                    continue;
                }
                record = process.next() => record?,
            };
            let Some(playpen::Output::Stdout(bytes) | playpen::Output::Stderr(bytes)) = record else {
                return Ok::<_, playpen::Error>(process.status().and_then(|status| status.code));
            };
            append_log(&mut tail, &mut truncated, &bytes);
            dirty = true;
        }
    }).await;
    let mut log = render_log(&mut tail, truncated);
    let status = match result {
        Ok(Ok(Some(0))) => CheckStatus::Passed,
        Ok(Ok(Some(125..=127) | None)) => CheckStatus::Error,
        Ok(Ok(Some(_))) => CheckStatus::Failed,
        Ok(Err(error)) => {
            use std::fmt::Write as _;
            let _ = writeln!(log, "\nPlaypen: {error}");
            CheckStatus::Error
        }
        Err(_) => {
            log.push_str("\nSandbox check timed out after 5 minutes.\n");
            CheckStatus::TimedOut
        }
    };
    if !preparation.is_empty() {
        let cut =
            log.ceil_char_boundary(log.len().saturating_sub(MAX_LOG_BYTES - preparation.len()));
        log.replace_range(..cut, &preparation);
    }
    let report = match guest
        .vm
        .guest()
        .read_file_limited(REPORT_PATH, MAX_REPORT_BYTES)
        .await
    {
        Ok(bytes) => match parse_report(&bytes) {
            Ok(report) => Some(report),
            Err(error) => {
                use std::fmt::Write as _;
                let _ = writeln!(log, "\nShelter CI: ignoring check report: {error}");
                None
            }
        },
        Err(error) => {
            // A passing run that opted out is fine; log that no report was collected.
            if status == CheckStatus::Passed {
                use std::fmt::Write as _;
                let _ = writeln!(
                    log,
                    "\nShelter CI: no structured report at {REPORT_PATH}: {error}"
                );
            }
            None
        }
    };
    (status, log, report)
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) async fn export_cache(
    guest: &playpen::Sandbox,
    outputs: &[&str],
    max: u64,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    use anyhow::ensure;
    let argv = std::iter::once("/bin/shelter-ci-export-cache").chain(outputs.iter().copied());
    let mut out = Vec::new();
    let mut tail = VecDeque::new();
    let mut truncated = false;
    let result = tokio::time::timeout(timeout, async {
        let mut process = guest.exec(argv, playpen::ExecOptions::default()).await?;
        while let Some(event) = process.next().await? {
            match event {
                playpen::Output::Stdout(bytes) => {
                    ensure!(
                        out.len() as u64 + bytes.len() as u64 <= max,
                        "the cache export exceeds the byte limit"
                    );
                    out.extend_from_slice(&bytes);
                }
                playpen::Output::Stderr(bytes) => append_log(&mut tail, &mut truncated, &bytes),
            }
        }
        ensure!(
            process.status().is_some_and(|status| status.success()),
            "the cache export did not succeed"
        );
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("the cache export timed out");
    match result.and_then(|result| result) {
        Ok(()) => Ok(out),
        Err(error) => {
            let detail = render_log(&mut tail, truncated);
            if detail.is_empty() {
                Err(error)
            } else {
                Err(anyhow::anyhow!("{error:#}\n{detail}"))
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn append_log(tail: &mut VecDeque<u8>, truncated: &mut bool, bytes: &[u8]) {
    let kept = &bytes[bytes.len().saturating_sub(MAX_LOG_BYTES)..];
    let overflow = (tail.len() + kept.len()).saturating_sub(MAX_LOG_BYTES);
    *truncated |= overflow != 0 || bytes.len() != kept.len();
    tail.drain(..overflow);
    tail.extend(kept);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) fn render_log(tail: &mut VecDeque<u8>, truncated: bool) -> String {
    let mut log = String::from_utf8_lossy(tail.make_contiguous()).into_owned();
    if truncated {
        log.insert_str(0, "[Earlier output truncated]\n");
    }
    log
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
async fn run_guest(
    _: &Runner,
    _: &Path,
    _: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<CheckReport>)> {
    bail!("Sandbox CI requires x86_64 Linux")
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
        let previous: CheckRun = StoredRun::find_by_statement(sql(
            "SELECT status, log, elapsed_ms, report FROM proposal_ci_runs WHERE proposal_id = ? AND commit_id = ?",
            ["proposal".into(), claimed.into()],
        )).one(&db).await.unwrap().unwrap().into();
        assert_eq!(previous.status, CheckStatus::Error);
        assert!(previous.log.contains("server stopped"));
    }
}
