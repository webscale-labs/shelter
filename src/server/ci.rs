//! An advisory CI slot in shelter-server. Playpen runs each check in a disposable VM.

use super::ci_automation as automation;
pub(crate) use super::ci_automation::{queue_proposal, queue_trunk};
use super::ci_options::{CiOptions, cache_project};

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
use crate::server::storage::ProjectPath;
use crate::server::subprojects::is_wiki;
use crate::server::typeid::UserId;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(super) use super::ci_guest as guest;

const EXPORT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_SOURCE_BYTES: usize = 64 << 20;
const MAX_SOURCE_ENTRIES: usize = 20_000;
pub(super) const MAX_LOG_BYTES: usize = 64 << 10;
pub(super) const MAX_REPORT_BYTES: usize = 64 << 10;
const MAX_RESULTS: usize = 256;
const MAX_RESULT_NAME_BYTES: usize = 256;
const MAX_RESULT_MESSAGE_BYTES: usize = 4096;
const MAX_RESULT_DURATION_MS: i64 = 86_400_000;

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

/// Sandbox CI needs Playpen, which runs only on x86_64 Linux. Elsewhere no [`guest::Machine`]
/// opens, so no [`Runner`] exists and nothing here can be reached.
#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub(super) mod guest {
    use std::collections::HashSet;
    use std::path::Path;

    use super::{CacheAccess, CheckReport, CheckStatus, CiOptions, RunUpdates, Runner};

    pub(crate) enum Machine {}

    impl Machine {
        pub(crate) fn open(_: &Path, _: &Path, _: &Path, _: &CiOptions) -> anyhow::Result<Self> {
            anyhow::bail!("Sandbox CI requires x86_64 Linux")
        }

        pub(in crate::server) fn image_id(&self) -> &str {
            match *self {}
        }

        pub(in crate::server) fn collect_caches(&self, _: &HashSet<String>) -> anyhow::Result<()> {
            match *self {}
        }
    }

    pub(in crate::server) fn clear_build_cache(_: &Path, _: &str) -> anyhow::Result<()> {
        anyhow::bail!("Sandbox CI requires x86_64 Linux")
    }

    pub(crate) enum PreparedGuest {}

    impl PreparedGuest {
        pub(crate) async fn close(self) {
            match self {}
        }
    }

    pub(crate) async fn start(
        runner: &Runner,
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
    ) -> (CheckStatus, String, Option<CheckReport>) {
        match *guest {}
    }

    pub(crate) async fn evaluate(
        guest: &PreparedGuest,
    ) -> Result<(Vec<u8>, String), (CheckStatus, String)> {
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

pub(super) type RunUpdates = tokio::sync::watch::Sender<Arc<CheckRun>>;

struct LiveCheck {
    path: String,
    number: i64,
    commit: String,
    updates: tokio::sync::watch::Receiver<Arc<CheckRun>>,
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
             PRIMARY KEY (proposal_id, commit_id)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    // Runs recorded before candidate identity and structured reports existed stay advisory: their
    // base_commit_id is null, so the checks gate treats them as not covering the candidate.
    add_missing_columns(db, "proposal_ci_runs", &["base_commit_id", "report"]).await?;
    // The single active slot is global, not per project. SQLite enforces it across requests.
    db.execute_raw(statement(
        "CREATE UNIQUE INDEX IF NOT EXISTS proposal_ci_one_active ON proposal_ci_runs (status) WHERE status = 'running'",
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
    pub(super) fn running(log: String) -> Self {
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

#[derive(Clone, FromQueryResult)]
pub(crate) struct RecordedRun {
    pub base_commit_id: Option<String>,
    pub status: CheckStatus,
}

/// Validates a guest-collected report. Malformed bounds fail the run, never pass it.
pub(super) fn parse_report(bytes: &[u8]) -> anyhow::Result<CheckReport> {
    ensure!(bytes.len() <= MAX_REPORT_BYTES, "check report is too large");
    let mut report: CheckReport = serde_json::from_slice(bytes).context("invalid check report")?;
    ensure!(
        report.results.len() <= MAX_RESULTS,
        "check report has more than {MAX_RESULTS} results"
    );
    for result in &mut report.results {
        ensure!(
            result.check.len() <= MAX_RESULT_NAME_BYTES
                && result.name.len() <= MAX_RESULT_NAME_BYTES,
            "check report has an overlong name"
        );
        if let Some(message) = result.message.as_mut() {
            ensure!(
                message.len() <= MAX_RESULT_MESSAGE_BYTES,
                "check report message is too long"
            );
        }
        result.duration_ms = result
            .duration_ms
            .map(|ms| ms.clamp(0, MAX_RESULT_DURATION_MS));
    }
    Ok(report)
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
pub struct ProposalCheck {
    /// The project is a wiki, which has no checks, also on a server that runs them.
    pub wiki: bool,
    pub enabled: bool,
    pub can_run: bool,
    pub run: Option<CheckRun>,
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
    access::readable(&state.db, &viewer.user().id, &path).await?;
    let wiki = is_wiki(&path);
    let enabled = state.ci.is_some() && !wiki;
    let can_run = enabled && can_maintain(state, &viewer.0, &path).await?;
    let run = read_run(state, &path, number, &commit).await?;
    Ok(ProposalCheck {
        wiki,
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
    StoredRun::find_by_statement(statement(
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

/// The events of the check of proposal `#number` at `commit` until it ends, or until `user` may no
/// longer read the project. The caller has checked that they may now.
pub(crate) async fn follow(
    state: &AppState,
    user: &UserId,
    path: &str,
    number: i64,
    commit: &str,
) -> treat::Result<impl futures::Stream<Item = treat::stream::StreamEvent<CheckRun>> + use<>> {
    use futures::StreamExt as _;
    let initial = read_run(state, path, number, commit)
        .await?
        .ok_or_else(treat::not_found)?;
    let pending = initial.pending();
    let target = (
        state.clone(),
        user.clone(),
        path.to_owned(),
        number,
        commit.to_owned(),
    );
    type Receiver = tokio::sync::watch::Receiver<Arc<CheckRun>>;
    let rest = futures::stream::unfold(
        pending.then_some((target, None::<Receiver>)),
        |next| async move {
            let (target, mut live) = next?;
            let (state, user, path, number, commit) = &target;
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
            access::find(&state.db, user, path).await.ok()??;
            let next = run.pending().then_some((target, live));
            Some((treat::stream::StreamEvent::new(run), next))
        },
    );
    Ok(futures::stream::once(async { treat::stream::StreamEvent::new(initial) }).chain(rest))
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
    let runner = state
        .ci
        .clone()
        .ok_or_else(|| ApiError::bad_request("ci_disabled", "Sandbox CI is not enabled"))?;
    let form = form.into_inner();
    let path = access::project_path(state, &viewer.user().id, &form.path).await?;
    if is_wiki(path.as_str()) {
        return Err(ApiError::bad_request("ci_disabled", "A wiki has no sandbox checks").into());
    }
    if !can_maintain(state, &viewer.0, &form.path).await? {
        return Err(ApiError::forbidden("Only project maintainers can run checks").into());
    }
    let user = viewer.user();
    let detail = crate::server::proposals::service::detail(state, user, &path, form.number).await?;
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
    let permit = runner
        .slot
        .clone()
        .try_acquire_owned()
        .map_err(|_| busy())?;
    if !claim(&state.db, &detail.proposal.id, &form.commit, &base)
        .await
        .map_err(ApiError::from)?
    {
        return Err(busy().into());
    }
    let state = state.clone();
    let updates = live_updates(&runner, form.path, form.number.into(), &form.commit);
    tokio::spawn(async move {
        let _permit = permit;
        run(
            &state,
            &runner,
            path,
            detail.proposal.id,
            form.commit,
            updates,
        )
        .await;
        collect_caches(&state, &runner).await;
    });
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
         ON CONFLICT (proposal_id, commit_id) DO UPDATE SET status = 'running', log = '', elapsed_ms = NULL, base_commit_id = ?",
        [proposal.into(), commit.into(), base.into(), base.into()],
    )).await?;
    Ok(result.rows_affected() == 1)
}

pub(super) async fn run(
    state: &AppState,
    runner: &Runner,
    path: ProjectPath,
    proposal: String,
    commit: String,
    updates: RunUpdates,
) -> CheckStatus {
    let start = Instant::now();
    let (status, log, report) = match run_isolated(
        state, runner, &path, &proposal, &commit, &updates,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            tracing::warn!(%path, %proposal, %commit, error = format_args!("{error:#}"), "sandbox CI could not run");
            (CheckStatus::Error, format!("{error:#}"), None)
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
        .execute_raw(statement(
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

async fn run_isolated(
    state: &AppState,
    runner: &Runner,
    path: &ProjectPath,
    proposal: &str,
    commit: &str,
    updates: &RunUpdates,
) -> anyhow::Result<(CheckStatus, String, Option<CheckReport>)> {
    let checkout = export_proposal(state, path, proposal, commit).await?;
    updates.send_replace(Arc::new(CheckRun::running(
        "Preparing locked dependencies…".into(),
    )));
    let guest = guest::start(
        runner,
        &checkout.source(),
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await?;
    let result = guest::check(&guest, &[], Some(updates)).await;
    guest.close().await;
    Ok(result)
}

/// Exports `commit` of the proposal's project. The path was read before the job got its slot, so
/// it may lead to another project by now.
async fn export_proposal(
    state: &AppState,
    path: &ProjectPath,
    proposal: &str,
    commit: &str,
) -> anyhow::Result<Checkout> {
    let project: String = state
        .db
        .query_one_raw(statement(
            "SELECT w.project_id FROM proposals p JOIN work_items w ON w.id = p.work_item_id
             WHERE p.id = ?",
            [proposal.into()],
        ))
        .await?
        .context("The proposal no longer exists")?
        .try_get_by_index(0)?;
    export_source(state, path, &project, commit).await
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
}

/// Exports `commit` of the project with the ID `project`, which must still be at `path`.
pub(super) async fn export_source(
    state: &AppState,
    path: &ProjectPath,
    project: &str,
    commit: &str,
) -> anyhow::Result<Checkout> {
    let temp = Arc::new(tempfile::Builder::new().prefix("shelter-ci-").tempdir()?);
    std::fs::create_dir(temp.path().join("source"))?;
    let id = CommitId::try_from_hex(commit).context("Invalid check commit")?;
    let project = tokio::time::timeout(
        EXPORT_TIMEOUT,
        export(state, path, project, id, temp.clone()),
    )
    .await
    .context("Exporting the selected commit timed out")??;
    Ok(Checkout { dir: temp, project })
}

async fn export(
    state: &AppState,
    path: &ProjectPath,
    project: &str,
    id: CommitId,
    temp: Arc<tempfile::TempDir>,
) -> anyhow::Result<Arc<Project>> {
    let snapshot = state
        .registry
        .snapshot(path)
        .await
        .context("Could not open the project")?;
    ensure!(
        rows::project_id(snapshot.project()).as_str() == project,
        "Another project took the path {path}"
    );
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
            "SELECT status, log, elapsed_ms, report FROM proposal_ci_runs WHERE proposal_id = ? AND commit_id = ?",
            ["proposal".into(), claimed.into()],
        )).one(&db).await.unwrap().unwrap().into();
        assert_eq!(previous.status, CheckStatus::Error);
        assert!(previous.log.contains("server stopped"));
    }

    #[tokio::test]
    async fn a_proposal_check_never_reads_another_project_at_its_path() {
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
        let path = f.project_path();
        let export = async || export_proposal(&f.state, &path, proposal.as_str(), &tip).await;
        let checkout = export().await.unwrap();
        let read = std::fs::read_to_string(checkout.source().join("a.txt")).unwrap();
        assert_eq!(read, "b\n");

        // Another project takes the path.
        f.relocate("alice/old").await;
        create_project(&f.app, f.path).await;
        let error = export().await.err().unwrap().to_string();
        assert_eq!(error, "Another project took the path alice/props");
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
        let checkout = export_source(&f.state, &f.project_path(), id.as_str(), &commit)
            .await
            .unwrap();
        for path in ["", "file", "dir", "dir/run", "dir/link"] {
            let meta = checkout.source().join(path).symlink_metadata().unwrap();
            assert_eq!(meta.mtime(), TIME, "{path:?}");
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
