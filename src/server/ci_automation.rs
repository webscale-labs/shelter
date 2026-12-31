//! Durable jobs for exact published refs and on-demand Flake page evaluation.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, ensure};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use shelter_effects::checkout::NO_FLAKE;
use shelter_proto::runner::{
    BuildPlan, JobLimits, ReproOutcome, ReproStatus, RunnerFileKind, SITE_FILE, SiteExport,
};

use super::ci::guest::{self, PreparedGuest};
use super::ci::{
    self, CacheAccess, CheckRun, CheckStatus, Checked, Checkout, LiveRunState, RunUpdates, Runner,
};
use super::ci_repro::{self, Rebuilt};
use crate::AppState;
use crate::server::ci_cache::{
    CACHE_SCAN_INTERVAL, MAX_CACHE_JOB, Published, fill_cache, is_main_output, missing_from_cache,
    project_caches_dev_shells, publish_cache, queue_cache_jobs, queue_missing_cache_jobs,
    queue_next_cache_job, record_exports,
};
use crate::server::ci_evaluations::impact_base;
use crate::server::ci_manifest::{
    FlakeChange, Manifest, compare, decode_stored_manifest, effects_of, has_eval_error,
    packages_to_build, parse_manifest,
};
use crate::server::db::write_txn;
use crate::server::error::ApiError;
use crate::server::nix_diff::ClosureSnapshot;
use crate::server::project::Project;
use crate::server::query::{column, exists, scalar, statement};
use crate::server::scip_index::{self, ScipResult};
use crate::server::secrets::{self, SecretUse};
use crate::server::sites;
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, ProposalId};

/// The flake output kind CI builds.
pub(super) const PACKAGES: &str = "packages";
pub(super) const EFFECTS: &str = "effects";
/// Indices of the project's code.
pub(super) const SCIP: &str = "scip";
/// Default devShell kind cached automatically on trunk when `projects.cache_dev_shells` is enabled.
pub(super) const DEV_SHELLS: &str = "devShells";
/// The system whose jobs have no suffix in their `job_key`, see [`job_key`].
pub(super) const BUILD_SYSTEM: &str = "x86_64-linux";
/// How often a job's end is stored as it is, before the job may end as an error instead.
const STORE_TRIES: u32 = 6;
/// The first pause between two tries, and the longest one.
const STORE_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });
const MAX_STORE_PAUSE: Duration = Duration::from_secs(30);
/// How often a job of this server looks whether its project is still there.
const GONE_INTERVAL: Duration = Duration::from_secs(2);

/// Native Nix system of this server's in-process runner.
pub(crate) fn local_system() -> &'static str {
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        "aarch64-linux"
    } else {
        BUILD_SYSTEM
    }
}
/// Page visits cannot occupy an unlimited fraction of the queue. Push jobs are not dropped.
const MAX_QUEUED_EVALUATIONS: i64 = 32;

/// `AUTOINCREMENT`, since snapshots of VMs, debug tokens, live output, and certificates name a job by
/// its ID: that of a deleted job must never become another one's.
///
/// - `lease_confirmed`: the runner said that it has the job. Before that, it did nothing with it.
/// - `unconfirmed`: how often in a row a runner took the job and never said that it has it.
/// - `effect_secrets`: the ID and name of each secret that an effect got, until the audit log has what it
///   used.
/// - `bookmark`: of a build or an effect, the bookmark that was pushed to.
/// - `trunk_seq`: the push of an effect, or the newest one that it stands for, and that of the build which
///   decided about the effects of its push.
/// - `effect_cert_key`: the public key that has the certificate of `effect_cert_issued_attempt`.
/// - `cache_failures`: the additions to the binary cache in a row that came to nothing, with this one once
///   it is over.
/// - `effects_ready`: of a build, 1 once it passed, also if it runs again and fails, and 2 if it only holds the
///   effects of its push up no more, as it has no runner. Of a check, that it ended because its last runner
///   was gone.
/// - `report`: the test results of a check, see [`CheckReport`](super::ci_report::CheckReport).
/// - `site_as_trunk`: of the check of a proposal, whether its plan found that it leaves the hosted site as trunk
///   has it.
pub(crate) const SCHEMA: &[&str] = &["CREATE TABLE IF NOT EXISTS sandbox_jobs (
     id INTEGER PRIMARY KEY AUTOINCREMENT,
     project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
     kind TEXT NOT NULL CHECK (kind IN ('trunk', 'proposal', 'eval', 'effect', 'scratch', 'reproducibility', 'cache', 'deploy')),
     job_key TEXT NOT NULL,
     commit_id TEXT NOT NULL,
     before_commit TEXT,
     proposal_id TEXT REFERENCES proposals (id) ON DELETE CASCADE,
     proposal_number INTEGER,
     status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'passed', 'failed', 'timed_out', 'error', 'superseded')),
     manifest TEXT,
     changes TEXT,
     log TEXT,
     image_id TEXT,
     build_graph TEXT,
     eval_stats TEXT,
     report TEXT,
     elapsed_ms INTEGER,
     target_system TEXT NOT NULL DEFAULT 'x86_64-linux',
     runner_id TEXT,
     lease_token_hash TEXT,
     lease_expires_at INTEGER,
     attempt INTEGER NOT NULL DEFAULT 0,
     earlier_attempts INTEGER NOT NULL DEFAULT 0,
     bookmark TEXT,
     effect_name TEXT,
     no_supersede INTEGER NOT NULL DEFAULT 0,
     result_json TEXT,
     effect_cert_issued_attempt INTEGER,
     effect_trigger TEXT,
     trunk_seq INTEGER,
     effect_hosts TEXT,
     effect_timeout_secs INTEGER,
     effect_derivation TEXT,
     effects_ready INTEGER NOT NULL DEFAULT 0,
     finished_at INTEGER,
     lease_confirmed INTEGER NOT NULL DEFAULT 0,
     unconfirmed INTEGER NOT NULL DEFAULT 0,
     effect_secrets TEXT,
     effect_cert_key TEXT,
     cache_failures INTEGER NOT NULL DEFAULT 0,
     site_as_trunk INTEGER,
     UNIQUE (project_id, kind, job_key)
 )",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_queued ON sandbox_jobs (kind, id) WHERE status = 'queued'",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_commit ON sandbox_jobs (project_id, commit_id, kind, id)",
        // A project's newest evaluations, without reading the manifests of all.
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_evaluated ON sandbox_jobs (project_id, target_system, id) WHERE kind = 'trunk' AND manifest IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_proposal ON sandbox_jobs (proposal_id, commit_id, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_bookmark ON sandbox_jobs (project_id, bookmark, kind, status, id)",
        // Whether a newer push to a bookmark has passed its builds.
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_pushes ON sandbox_jobs (project_id, bookmark, trunk_seq) WHERE trunk_seq IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_lease ON sandbox_jobs (status, lease_expires_at) WHERE status = 'running'",
];

/// How often a job is started again after a server or a runner disappeared with it.
pub(super) const MAX_ATTEMPTS: i64 = 2;

/// Ends or requeues the jobs that ran in this server's process when it stopped. Those of remote runners
/// go on: their leases end if their runners are gone too.
pub(crate) async fn recover(db: &DatabaseConnection) -> Result<(), DbErr> {
    let txn = write_txn(db).await?;
    let effects = "SELECT id FROM sandbox_jobs
                   WHERE status = 'running' AND runner_id IS NULL AND kind = 'effect'";
    let effects: Vec<i64> = column(&txn, effects, []).await?;
    for effect in effects {
        secrets::record_end(&txn, effect, None).await?;
    }
    // An effect may have changed something already, and a job that was running at every crash may
    // be what causes them.
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'error', finished_at = ?, cache_failures = cache_failures + (kind = 'cache'),
             log = CASE kind WHEN 'effect'
                 THEN COALESCE(log, '') || '\nInterrupted by a server restart. Effects are not run again by themselves.'
                 ELSE 'The server stopped twice while this job ran; not retried.' END
         WHERE status = 'running' AND runner_id IS NULL AND (kind = 'effect' OR attempt - earlier_attempts >= ?)",
        [now_millis().into(), MAX_ATTEMPTS.into()],
    ))
    .await?;
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs SET status = 'queued', log = NULL
         WHERE status = 'running' AND runner_id IS NULL",
        [],
    ))
    .await?;
    txn.commit().await
}

/// The key of the job on `system` that `key` queues, on each system one.
pub(super) fn job_key(key: &str, system: &str) -> String {
    if system == BUILD_SYSTEM {
        key.to_owned()
    } else {
        format!("{key}:{system}")
    }
}

/// Queues the build of `after`, the new tip of the default bookmark `bookmark`, for every system that has a
/// runner, or had one before a restore paused it.
/// `local` says whether this server runs jobs itself.
pub(crate) async fn queue_trunk(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    seq: u64,
    bookmark: &str,
    before: Option<&str>,
    after: &str,
    local: bool,
) -> Result<(), DbErr> {
    let systems = super::ci_runners::push_systems(tx, project, local).await?;
    for system in systems {
        tx.execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, bookmark, before_commit, commit_id, target_system)
             VALUES (?, 'trunk', ?, ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project.as_str().into(),
                job_key(&seq.to_string(), &system).into(),
                bookmark.into(),
                before.into(),
                after.into(),
                system.into(),
            ],
        ))
        .await?;
    }
    Ok(())
}

/// Queues the checks of a proposal's new tip, and its evaluation, which the Nix impact card compares
/// with trunk's. `local` says whether this server runs jobs itself.
pub(crate) async fn queue_proposal(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    proposal: &ProposalId,
    number: i32,
    commit: &str,
    base: &str,
    version: i32,
    local: bool,
) -> Result<(), DbErr> {
    let run = ProposalRun {
        project,
        proposal: proposal.as_str(),
        number,
        commit,
        base,
        key: format!("{proposal}:{version}"),
    };
    queue_checks(tx, &run, local).await?;
    queue_evaluation(tx, project, commit, Some(number), local).await?;
    Ok(())
}

/// The checks of a commit of a proposal, on every system that has a runner. They wait for a paused one.
pub(super) struct ProposalRun<'a> {
    pub(super) project: &'a ProjectId,
    pub(super) proposal: &'a str,
    pub(super) number: i32,
    pub(super) commit: &'a str,
    pub(super) base: &'a str,
    /// Unique among the runs of the project. A second one with it queues nothing.
    pub(super) key: String,
}

/// Queues `run`. `local` says whether this server runs jobs itself.
pub(super) async fn queue_checks(
    db: &impl ConnectionTrait,
    run: &ProposalRun<'_>,
    local: bool,
) -> Result<(), DbErr> {
    for system in super::ci_runners::check_systems(db, run.project, local).await? {
        db.execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, proposal_id, proposal_number, commit_id, before_commit, target_system)
             VALUES (?, 'proposal', ?, ?, ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                run.project.as_str().into(),
                job_key(&run.key, &system).into(),
                run.proposal.into(),
                run.number.into(),
                run.commit.into(),
                run.base.into(),
                system.into(),
            ],
        ))
        .await?;
    }
    Ok(())
}

/// Evaluates `commit`, the tip of proposal `#number`, again if that failed: its jobs can fetch more now.
pub(super) async fn evaluate_again(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
    number: i32,
    local: bool,
) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "DELETE FROM sandbox_jobs WHERE project_id = ? AND commit_id = ? AND kind = 'eval'
         AND status IN ('failed', 'timed_out', 'error')",
        [project.as_str().into(), commit.into()],
    ))
    .await?;
    queue_evaluation(db, project, commit, Some(number), local).await?;
    Ok(())
}

/// Deletes the queued evaluation `job` if the SQL condition `abandoned` still holds for it, and queues it
/// for another system if one has a runner. Without the row, a visit to its page can queue it again.
pub(super) async fn move_evaluation(
    state: &AppState,
    job: &Job,
    abandoned: &str,
) -> Result<bool, DbErr> {
    let local = state.ci.is_some();
    let (project, commit) = (&job.project_id, &job.commit_id);
    let txn = write_txn(&state.db).await?;
    let sql = format!("DELETE FROM sandbox_jobs AS j WHERE id = ? AND {abandoned}");
    let deleted = txn.execute_raw(statement(sql, [job.id.into()])).await?;
    if deleted.rows_affected() == 0 {
        return Ok(false);
    }
    let systems = super::ci_runners::eligible_systems(&txn, project, local).await?;
    let queued = !systems.is_empty()
        && queue_evaluation(&txn, project, commit, job.proposal_number, local).await?;
    txn.commit().await?;
    if queued {
        state.runner_hub.notify_jobs();
    } else {
        finished(state, job).await;
    }
    Ok(true)
}

/// Queues an evaluation of `commit`, unless a job has evaluated it or will. Returns whether it did.
///
/// `proposal` is the number of the proposal whose tip it is, or `None` for a page visit. Page visits
/// run first, and only they are refused when the queue is full. The row's `proposal_id` stays empty:
/// it marks the jobs that run a proposal's checks.
pub(super) async fn queue_evaluation(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
    proposal: Option<i32>,
    local: bool,
) -> Result<bool, DbErr> {
    let mut systems = super::ci_runners::eligible_systems(db, project, local).await?;
    if systems.is_empty() {
        systems = super::ci_runners::check_systems(db, project, local).await?;
    }
    let target_system = systems
        .iter()
        .find(|s| s.as_str() == local_system())
        .or_else(|| systems.first())
        .map_or(local_system(), String::as_str);
    let inserted = db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, proposal_number)
             SELECT ?1, 'eval', ?3, ?2, ?5, ?6
             WHERE NOT EXISTS (
                 SELECT 1 FROM sandbox_jobs WHERE project_id = ?1 AND commit_id = ?2
                 AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ?3 OR status = 'passed')))
             )
             AND (?6 IS NOT NULL OR ?4 > (
                 SELECT count(*) FROM sandbox_jobs
                 WHERE kind = 'eval' AND status = 'queued' AND proposal_number IS NULL
             ))
             ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project.as_str().into(),
                commit.into(),
                evaluation_key(commit).into(),
                MAX_QUEUED_EVALUATIONS.into(),
                target_system.into(),
                proposal.into(),
            ],
        ))
        .await?;
    Ok(inserted.rows_affected() > 0)
}

/// The key embeds the evaluator version: bump `fetch-v1` to retry evaluations that failed under
/// another evaluator. Successful manifests and the history of push jobs remain valid.
pub(super) fn evaluation_key(commit: &str) -> String {
    format!("fetch-v1:{commit}")
}

#[shelter_macros::stored_enum]
pub(super) enum JobKind {
    Trunk,
    Proposal,
    Eval,
    Effect,
    Scratch,
    Reproducibility,
    /// Adds packages of trunk to the binary cache that it lacks.
    Cache,
    /// A build of a deploy bookmark that is not the default one. It publishes nothing.
    Deploy,
}

impl JobKind {
    /// Whether jobs of this kind add to the project's binary cache and its build cache: they build what
    /// is on trunk.
    pub(super) fn publishes(self) -> bool {
        matches!(self, Self::Trunk | Self::Cache)
    }

    /// Whether nobody waits for jobs of this kind, so that they end early for those of [`URGENT`].
    pub(super) fn gives_way(self) -> bool {
        matches!(self, Self::Reproducibility | Self::Cache)
    }
}

/// What a runner has to know of a row of `sandbox_jobs`.
#[derive(Clone, Debug, FromQueryResult)]
pub(super) struct Job {
    pub(super) id: i64,
    pub(super) project_id: ProjectId,
    pub(super) kind: JobKind,
    pub(super) commit_id: String,
    pub(super) before_commit: Option<String>,
    pub(super) proposal_id: Option<String>,
    pub(super) proposal_number: Option<i32>,
    pub(super) target_system: String,
    pub(super) bookmark: Option<String>,
    /// The effect of an effect job, the only one that a scratch run dry-runs, or the output kind that a
    /// reproducibility job rebuilds.
    pub(super) effect_name: Option<String>,
    pub(super) effect_trigger: Option<String>,
    pub(super) effect_timeout_secs: Option<i32>,
    /// What the build that queued the effect evaluated it to.
    pub(super) effect_derivation: Option<String>,
    /// Counts all runs of the job, so that what one of them left is never taken for another's.
    pub(super) attempt: i64,
    /// The value of `attempt` when a maintainer last started the job again.
    pub(super) earlier_attempts: i64,
}

/// The columns of a [`Job`].
pub(super) const JOB_ROW: &str =
    "id, project_id, kind, commit_id, before_commit, proposal_id, proposal_number, target_system,
     bookmark, effect_name, effect_trigger, effect_timeout_secs, effect_derivation, attempt,
     earlier_attempts";

/// The order in which queued jobs `j` start: builds and checks, effects, scratch runs, evaluations for
/// page visits, those of proposal tips, additions to the binary cache, and rebuilds.
pub(super) const JOB_ORDER: &str = "CASE j.kind
        WHEN 'effect' THEN 1
        WHEN 'scratch' THEN 2
        WHEN 'eval' THEN 3 + (j.proposal_number IS NOT NULL)
        WHEN 'cache' THEN 5
        WHEN 'reproducibility' THEN 6
        ELSE 0 END, j.id";

impl Job {
    pub(super) async fn find(db: &impl ConnectionTrait, id: i64) -> anyhow::Result<Self> {
        let sql = format!("SELECT {JOB_ROW} FROM sandbox_jobs WHERE id = ?");
        let row = Self::find_by_statement(statement(sql, [id.into()]));
        row.one(db).await?.context("The job no longer exists")
    }

    /// How often the job ran since the push, or since a maintainer started it again. At most
    /// [`MAX_ATTEMPTS`].
    pub(super) fn tries(&self) -> i64 {
        self.attempt - self.earlier_attempts
    }

    /// Whether the job builds a bookmark that deploys: its result decides whether effects run.
    pub(super) fn builds_bookmark(&self) -> bool {
        matches!(self.kind, JobKind::Trunk | JobKind::Deploy)
    }
}

pub(crate) fn spawn(state: &AppState) {
    let state = state.clone();
    state
        .clone()
        .every(CACHE_SCAN_INTERVAL, |state| async move {
            if let Err(error) = queue_missing_cache_jobs(&state).await {
                tracing::warn!("could not look for packages that binary caches lack: {error}");
            }
        });
    let Some(runner) = state.ci.clone() else {
        return;
    };
    state.background.clone().spawn(async move {
        // Another image, lower limits or a deleted project may have left caches to remove.
        if let Ok(_permit) = runner.slot.acquire().await {
            ci::collect_caches(&state, &runner).await;
        }
        while !state.background.is_stopping() {
            match run_next(&state, &runner).await {
                Ok(true) => continue,
                Ok(false) => (),
                Err(error) => tracing::error!(%error, "sandbox job queue failed"),
            }
            let pause = tokio::time::sleep(Duration::from_millis(500));
            state.background.until_stop(pause).await;
        }
    });
}

/// The condition for a queued job `j` that the in-process runner takes. Effects have a loop of their own.
fn local_job() -> String {
    format!(
        "j.status = 'queued' AND j.kind <> 'effect' AND j.target_system = ?1 AND {}",
        super::ci_runners::local_serves("j.project_id")
    )
}

/// Starts the next job for this server's own runner.
pub(super) async fn claim_next(db: &DatabaseConnection) -> Result<Option<Job>, DbErr> {
    let sql = format!(
        "UPDATE sandbox_jobs SET status = 'running', attempt = attempt + 1, unconfirmed = 0, log = NULL
         WHERE id = (SELECT j.id FROM sandbox_jobs j WHERE {} ORDER BY {JOB_ORDER} LIMIT 1)
         RETURNING {JOB_ROW}",
        local_job()
    );
    Job::find_by_statement(statement(sql, [local_system().into()]))
        .one(db)
        .await
}

pub(crate) async fn run_next(state: &AppState, runner: &Arc<Runner>) -> Result<bool, DbErr> {
    let waiting = format!("SELECT 1 FROM sandbox_jobs j WHERE {} LIMIT 1", local_job());
    if !exists(&state.db, waiting, [local_system().into()]).await? {
        return Ok(false);
    }
    // What is most urgent once there is room runs next, unless the server stops: that would only cut
    // the job off.
    let Some(Ok(_permit)) = state.background.until_stop(runner.slot.acquire()).await else {
        return Ok(false);
    };
    let Some(job) = claim_next(&state.db).await? else {
        return Ok(false);
    };
    let run = {
        let (state, runner, job) = (state.clone(), runner.clone(), job.clone());
        async move { execute(&state, &runner, &job).await }
    };
    let Some(result) = run_while_wanted(&state.db, job.id, run).await else {
        ci::collect_caches(state, runner).await;
        return Ok(true);
    };
    let outcome = result.unwrap_or_else(|error| {
        tracing::warn!(job = job.id, project = job.project_id.as_str(), commit = %job.commit_id, error = format_args!("{error:#}"), "sandbox job failed");
        Outcome::without_manifest(CheckStatus::Error, format!("{error:#}"))
    });
    if outcome.status == CheckStatus::Error && state.background.is_stopping() {
        // What stops the server may have ended the VM too. Still `running`, it runs again after the start.
        tracing::info!(
            job = job.id,
            "a job failed while the server stops; it runs again after the start"
        );
        return Ok(true);
    }
    // The image a manifest came from; the other columns do not depend on it.
    let image = outcome
        .manifest
        .is_some()
        .then(|| runner.machine.image_id().to_owned());
    let stored = store_outcome(state, &job, Holder::Server, outcome, image).await;
    ci::collect_caches(state, runner).await;
    if stored {
        finished(state, &job).await;
        // The effects of the push may wait now, for any runner.
        state.runner_hub.notify_jobs();
    }
    Ok(true)
}

/// Runs `run` for the job `id` of this server, on a task of its own: a panic must end the job, and not its
/// queue. `None` if the job no longer runs, as its project was deleted. Then `run` stops, with its VM, as it
/// does when this future is dropped.
pub(super) async fn run_while_wanted<T: Send + 'static>(
    db: &DatabaseConnection,
    id: i64,
    run: impl Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Option<anyhow::Result<T>> {
    let mut task = tokio::task::JoinSet::new();
    task.spawn(run);
    let gone = async {
        loop {
            tokio::time::sleep(GONE_INTERVAL).await;
            let running = "SELECT 1 FROM sandbox_jobs WHERE id = ? AND status = 'running'";
            // Without an answer the job goes on.
            if let Ok(false) = exists(db, running, [id.into()]).await {
                return;
            }
        }
    };
    tokio::select! {
        Some(ended) = task.join_next() => Some(ended.map_err(anyhow::Error::from).flatten()),
        () = gone => {
            tracing::info!(job = id, "stopping a job that no longer exists");
            // The slot is free once the VM is gone.
            task.shutdown().await;
            None
        }
    }
}

/// Whether `error` is one of this server, such as a busy database, which the next try may not have.
pub(super) fn is_passing(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.is::<DbErr>()
            || cause
                .downcast_ref::<ApiError>()
                .is_some_and(|error| error.status.is_server_error())
    })
}

/// Does `work`, which a job needs from the database, up to [`STORE_TRIES`] times while its errors
/// [may pass](is_passing). It has to be safe to repeat.
pub(super) async fn persist<T, F: Future<Output = anyhow::Result<T>>>(
    work: impl Fn() -> F,
) -> anyhow::Result<T> {
    let mut pause = STORE_PAUSE;
    for _ in 1..STORE_TRIES {
        match work().await {
            Err(error) if is_passing(&error) => {
                tracing::warn!("the database is busy; trying again for a CI job: {error:#}");
            }
            done => return done,
        }
        tokio::time::sleep(pause).await;
        pause *= 2;
    }
    work().await
}

/// Who has the job that ends. Remote runners have it by the hash of their lease token.
#[derive(Clone, Copy)]
pub(super) enum Holder<'a> {
    Server,
    /// Gave the result, which counts only while it may have the job.
    Runner(&'a str),
    /// Lost the job, and this server ends it.
    Lost(&'a str),
}

/// Ends `job` with `outcome`, if `holder` still has it. Gives whether it did. Tries until the database
/// takes it: a job that stays `running` holds up others, and nothing else would end it. After
/// [`STORE_TRIES`], an error is tried too. The effects of a push that passed are queued in the same
/// transaction, as they must not run if the build ends otherwise, and its site goes online in it.
pub(super) async fn store_outcome(
    state: &AppState,
    job: &Job,
    holder: Holder<'_>,
    mut outcome: Outcome,
    image: Option<String>,
) -> bool {
    ci::limit_log(&mut outcome.log);
    let mut pause = STORE_PAUSE;
    for tries in 1u32.. {
        let whole = try_store_outcome(state, job, holder, outcome.clone(), image.clone());
        let error = match whole.await {
            Ok(stored) => return stored,
            Err(error) => error,
        };
        tracing::error!(
            job = job.id,
            tries,
            "could not store the end of a CI job: {error}"
        );
        if tries >= STORE_TRIES {
            let lost = Outcome {
                result: outcome.result.clone(),
                elapsed_ms: outcome.elapsed_ms,
                uses: outcome.uses.clone(),
                ..Outcome::without_manifest(
                    CheckStatus::Error,
                    format!(
                        "The job ended as {:?}, but the database did not take its result: {error}",
                        outcome.status
                    ),
                )
            };
            if let Ok(stored) = try_store_outcome(state, job, holder, lost, None).await {
                return stored;
            }
        }
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(MAX_STORE_PAUSE);
    }
    unreachable!("the loop has no end")
}

async fn try_store_outcome(
    state: &AppState,
    job: &Job,
    holder: Holder<'_>,
    outcome: Outcome,
    image: Option<String>,
) -> anyhow::Result<bool> {
    let (lease, counts) = match holder {
        Holder::Server => (None, "TRUE".to_owned()),
        Holder::Runner(lease) => (Some(lease), super::ci_runners::keeps_job()),
        Holder::Lost(lease) => (Some(lease), "TRUE".to_owned()),
    };
    // That of a scratch run is part of its log.
    let report = outcome.report.filter(|_| job.kind == JobKind::Proposal);
    let txn = write_txn(&state.db).await?;
    let stored = txn
        .execute_raw(statement(
            format!(
                "UPDATE sandbox_jobs
                 SET status = ?, manifest = ?, changes = ?, log = ?, image_id = ?, build_graph = ?,
                     eval_stats = ?, report = ?, elapsed_ms = ?, result_json = COALESCE(?, result_json),
                     finished_at = ?, lease_expires_at = NULL,
                     cache_failures = CASE WHEN kind <> 'cache' OR ? THEN 0 ELSE cache_failures + 1 END
                 WHERE id = ? AND status = 'running' AND lease_token_hash IS ? AND {counts}"
            ),
            [
                sea_orm::ActiveEnum::to_value(&outcome.status).into(),
                outcome.manifest.into(),
                outcome.changes.into(),
                outcome.log.into(),
                image.into(),
                outcome.build_graph.into(),
                outcome.eval_stats.into(),
                report.into(),
                outcome.elapsed_ms.into(),
                outcome.result.into(),
                now_millis().into(),
                outcome.progress.into(),
                job.id.into(),
                lease.into(),
            ],
        ))
        .await?;
    let stored = stored.rows_affected() > 0;
    if stored {
        secrets::record_end(&txn, job.id, outcome.uses.as_deref()).await?;
        if outcome.status == CheckStatus::Passed && job.builds_bookmark() {
            let local = state.ci.is_some();
            super::ci_effects::enqueue_effects_for_push(&txn, job.id, local).await?;
            if job.kind == JobKind::Trunk {
                txn.execute_raw(statement(
                    "UPDATE ci_projects SET cache_held = 0 WHERE project_id = ? AND cache_held = 1",
                    [job.project_id.as_str().into()],
                ))
                .await?;
            }
        }
        if matches!(job.kind, JobKind::Trunk | JobKind::Proposal) && state.hosting.is_some() {
            let network = super::site_apps::has_network(state.apps.as_ref());
            let disks = state.apps.as_ref().and_then(|apps| apps.disks());
            let passed = outcome.status == CheckStatus::Passed;
            sites::settle(&txn, job, passed, network, disks).await?;
        }
    }
    txn.commit().await?;
    Ok(stored)
}

/// Tells who waits for `job` that it has ended, on whichever runner.
pub(super) async fn finished(state: &AppState, job: &Job) {
    let of_proposal = job.kind == JobKind::Proposal
        || (job.kind == JobKind::Eval && job.proposal_number.is_some());
    if of_proposal {
        crate::server::lock_update::auto_merge::on_proposal_checks_finished(
            state,
            &job.project_id,
            job.proposal_id.as_deref(),
            &job.commit_id,
        )
        .await;
    }
    if matches!(job.kind, JobKind::Trunk | JobKind::Proposal)
        && let Err(error) = sites::finished(state, job).await
    {
        // The next deployment removes what is left.
        tracing::warn!(
            project = job.project_id.as_str(),
            job = job.id,
            "could not clean up the project's sites: {error}"
        );
    }
    let queued = match job.kind {
        JobKind::Trunk => queue_cache_jobs(state, &job.project_id, job.id, true).await,
        JobKind::Cache => queue_next_cache_job(state, &job.project_id).await,
        _ => return,
    };
    // The job is over, whatever becomes of this. The next look finds what is missing.
    if let Err(error) = queued {
        tracing::warn!(
            project = job.project_id.as_str(),
            job = job.id,
            "could not look for packages that the binary cache lacks: {error:#}"
        );
    }
}

#[derive(Clone)]
pub(super) struct Outcome {
    pub(super) status: CheckStatus,
    pub(super) manifest: Option<String>,
    pub(super) changes: Option<String>,
    pub(super) log: String,
    pub(super) build_graph: Option<String>,
    pub(super) eval_stats: Option<String>,
    /// The summary of an effect.
    pub(super) result: Option<String>,
    /// The test results of a proposal's checks.
    pub(super) report: Option<String>,
    pub(super) elapsed_ms: Option<i32>,
    /// Whether a cache job added a derivation, or tried one that counts.
    pub(super) progress: bool,
    /// What the job used of the project's secrets, for the audit log. `None` if nobody can say.
    pub(super) uses: Option<Vec<SecretUse>>,
}

impl Outcome {
    pub(super) fn without_manifest(status: CheckStatus, log: String) -> Self {
        Self {
            status,
            log,
            manifest: None,
            changes: None,
            build_graph: None,
            eval_stats: None,
            result: None,
            report: None,
            elapsed_ms: None,
            progress: false,
            uses: Some(Vec::new()),
        }
    }

    /// Of a commit with nothing to evaluate.
    pub(super) fn no_flake() -> Self {
        Self::without_manifest(CheckStatus::Passed, NO_FLAKE.to_owned())
    }

    /// Adds what the evaluation gave.
    pub(super) fn with_manifest(
        mut self,
        manifest: &Manifest,
        changes: Option<&[FlakeChange]>,
    ) -> Result<Self, serde_json::Error> {
        self.eval_stats = manifest.stats_json();
        self.manifest = Some(serde_json::to_string(manifest)?);
        self.changes = changes.map(serde_json::to_string).transpose()?;
        Ok(self)
    }
}

impl From<Checked> for Outcome {
    fn from(checked: Checked) -> Self {
        Self {
            build_graph: checked.graph,
            report: checked.report,
            ..Self::without_manifest(checked.status, checked.log)
        }
    }
}

async fn execute(state: &AppState, runner: &Arc<Runner>, job: &Job) -> anyhow::Result<Outcome> {
    match job.kind {
        JobKind::Trunk | JobKind::Deploy | JobKind::Eval => run_flake(state, runner, job).await,
        JobKind::Proposal => ci::run(state, runner, job).await,
        JobKind::Scratch => super::ci_scratch::run(state, runner, job).await,
        JobKind::Reproducibility => run_packages(state, runner, job, CacheAccess::Read).await,
        JobKind::Cache => run_packages(state, runner, job, CacheAccess::ReadWrite).await,
        JobKind::Effect => anyhow::bail!("Effects have a queue of their own"),
    }
}

/// The NARs of a rebuild that one output may have.
pub(super) const MAX_REBUILD_NAR: u64 = RunnerFileKind::ReproNar.max_bytes();

/// A VM with a checkout, which has to be there as long.
pub(super) struct JobVm {
    pub(super) guest: PreparedGuest,
    pub(super) checkout: Checkout,
}

impl JobVm {
    /// The VM for `commit` of the job's project. `None` if there is nothing to evaluate in it. Says in
    /// `updates` that it starts.
    pub(super) async fn start(
        state: &AppState,
        runner: &Runner,
        job: &Job,
        commit: &str,
        access: CacheAccess,
        updates: Option<&RunUpdates>,
    ) -> anyhow::Result<Option<Self>> {
        let checkout = persist(|| ci::export_source(state, &job.project_id, commit)).await?;
        if !checkout.has_nix_entrypoint()? {
            return Ok(None);
        }
        if let Some(updates) = updates {
            updates.send_replace(Arc::new(LiveRunState {
                run: CheckRun::running("Preparing locked dependencies…".into()),
                graph: None,
            }));
        }
        let bookmark = job.bookmark.as_deref();
        let guest = guest::start(state, runner, &checkout, Some(job.id), bookmark, access).await?;
        Ok(Some(Self { guest, checkout }))
    }

    pub(super) async fn close(self) {
        self.guest.close().await;
    }
}

/// Adds packages to the binary cache or rebuilds some, as the kind of `job` says.
async fn run_packages(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    access: CacheAccess,
) -> anyhow::Result<Outcome> {
    let Some(vm) = JobVm::start(state, runner, job, &job.commit_id, access, None).await? else {
        return Ok(Outcome::no_flake());
    };
    let result = do_packages(state, runner, job, &vm).await;
    vm.close().await;
    result
}

async fn do_packages(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    vm: &JobVm,
) -> anyhow::Result<Outcome> {
    let (guest, project) = (&vm.guest, &vm.checkout.project);
    let (manifest, mut log) = match evaluate(guest).await {
        Ok(evaluated) => evaluated,
        Err((status, error)) => return Ok(Outcome::without_manifest(status, error)),
    };
    let plan = persist(|| plan_builds(state, project, job, &manifest, None, false)).await?;
    log.push_str(&plan.note);
    if job.kind == JobKind::Cache {
        fill_cache(state, runner, guest, project, job, &manifest, &plan, log).await
    } else {
        rebuild_outputs(state, runner, guest, job, &manifest, &plan, log).await
    }
}

/// Whether `job` ends before the package at `index` of `plan`, which `log` then says: after `limit_secs`,
/// or for `others` that are more urgent, as this one has the only slot.
pub(super) async fn ends_before(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    plan: &BuildPlan,
    index: usize,
    (started, limit_secs): (Instant, u64),
    others: &str,
    log: &mut String,
) -> bool {
    let reason = if started.elapsed() >= Duration::from_secs(limit_secs) {
        "The time is up"
    } else if index > 0 && must_make_room(state, runner, job).await {
        others
    } else {
        return false;
    };
    let left = plan.packages.len() - index;
    let _ = writeln!(
        log,
        "{reason}; {left} derivation(s) are left for the next run."
    );
    true
}

/// Rebuilds the outputs that `job` names, one derivation at a time, and records each result at once.
async fn rebuild_outputs(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    job: &Job,
    manifest: &Manifest,
    plan: &BuildPlan,
    mut log: String,
) -> anyhow::Result<Outcome> {
    let limits = JobLimits::default();
    let time = (Instant::now(), limits.rebuild_total_secs);
    let mut nar_bytes = limits.rebuild_nar_bytes;
    let mut results = Vec::new();
    for (index, derivation) in plan.packages.iter().enumerate() {
        let others = "Other jobs wait";
        if ends_before(state, runner, job, plan, index, time, others, &mut log).await {
            break;
        }
        let nars = tempfile::Builder::new()
            .prefix("rebuild-")
            .tempdir_in(runner.machine.scratch())?;
        let limit = Duration::from_secs(limits.rebuild_secs);
        let max = nar_bytes.min(MAX_REBUILD_NAR);
        let (outcome, kept) = guest::rebuild(vm, derivation, limit, max, nars.path()).await?;
        nar_bytes = nar_bytes.saturating_sub(kept);
        let (result, line) = record_rebuild(state, job, manifest, &outcome, nars.path()).await?;
        results.push(result);
        log.push_str(&line);
    }
    let status = rebuild_status(&results, &mut log);
    Ok(Outcome::without_manifest(status, log))
}

/// The result of a reproducibility job whose rebuilds ended as `results`.
pub(super) fn rebuild_status(results: &[ReproStatus], log: &mut String) -> CheckStatus {
    if results.is_empty() {
        log.push_str("Nothing was rebuilt.\n");
        return CheckStatus::Error;
    }
    if results
        .iter()
        .all(|status| *status == ReproStatus::Reproducible)
    {
        CheckStatus::Passed
    } else {
        CheckStatus::Failed
    }
}

/// Records a rebuild for each output of `manifest` that it is for. Gives its result, and a line for
/// the job's log.
pub(super) async fn record_rebuild(
    state: &AppState,
    job: &Job,
    manifest: &Manifest,
    outcome: &ReproOutcome,
    nars: &Path,
) -> anyhow::Result<(ReproStatus, String)> {
    let kind = job.effect_name.as_deref().unwrap_or(PACKAGES);
    let names: Vec<String> = manifest
        .outputs
        .iter()
        .filter(|output| {
            output.kind == kind
                && output.system.as_deref() == Some(&*job.target_system)
                && output.derivation.as_deref() == Some(&*outcome.derivation)
        })
        .map(|output| output.name.clone())
        .collect();
    ensure!(
        !names.is_empty(),
        "{} is no {kind} output of the commit",
        outcome.derivation
    );
    let rebuilt = Rebuilt {
        project: &job.project_id,
        commit: &job.commit_id,
        system: &job.target_system,
        kind,
        names: &names,
    };
    // The hashes decide, not what a runner makes of them.
    let status = ci_repro::record(state, &rebuilt, outcome, nars).await?;
    let result = match status {
        ReproStatus::Reproducible => "the same",
        ReproStatus::Differs => "different",
        ReproStatus::Failed => "failed",
    };
    let mut line = format!("Rebuilt {kind}.{}: {result}\n", names.join(", "));
    if status == ReproStatus::Failed {
        line.push_str(&outcome.log);
        line.push('\n');
    }
    Ok((status, line))
}

/// The condition that people wait for the job `j`, so that rebuilds and additions to the binary cache make
/// room for it.
pub(super) const URGENT: &str = "j.kind IN ('trunk', 'deploy', 'proposal', 'scratch', 'effect')";

/// Whether `job`, which nobody waits for, has to end before its next package: a build, a check or a
/// deployment waits for this server's own runner, someone clears the build cache, or the server stops.
async fn must_make_room(state: &AppState, runner: &Runner, job: &Job) -> bool {
    let waits = async {
        if runner.is_wanted()
            || state.background.is_stopping()
            || (job.kind == JobKind::Cache
                && super::ci_runners::cache_jobs_held(&state.db, &job.project_id).await?)
        {
            return Ok(true);
        }
        let sql = format!(
            "SELECT 1 FROM sandbox_jobs j WHERE {} AND {URGENT} LIMIT 1",
            local_job()
        );
        exists(&state.db, sql, [local_system().into()]).await
    };
    waits.await.unwrap_or_else(|error| {
        // What the job did so far must not be lost with it.
        tracing::warn!(job = job.id, "could not look for waiting jobs: {error}");
        true
    })
}

/// Fails a check that passed although [`has_eval_error`], and says so in `log`. `nix flake check` leaves
/// out what it doesn't know, such as `homeConfigurations`, `deploy` and `herculesCI`, and the build of
/// trunk would fail on them.
pub(super) fn fail_on_eval_errors(
    manifest: &Manifest,
    system: &str,
    status: &mut CheckStatus,
    log: &mut String,
) {
    if *status != CheckStatus::Passed || !has_eval_error(manifest, system) {
        return;
    }
    *status = CheckStatus::Failed;
    log.push_str("\n\nThe checks passed, but not every output evaluates:\n");
    let errors = manifest.outputs.iter().filter(|output| {
        output.kind != SCIP && output.system.as_deref().is_none_or(|own| own == system)
    });
    for error in errors.filter_map(|output| output.error.as_deref()).take(16) {
        let _ = writeln!(log, "- {error}");
    }
}

/// The packages of `manifest` that changed since the last build of the bookmark of `job` that passed, or since
/// the revision before the first one if none did. A build in between may have failed on any of them, or there
/// was none, so this one can't pass without them.
///
/// Nothing tells which of them a build that didn't pass has built, so this gives all. A cache that has them
/// makes that cheap: builds of trunk and cache jobs fill one, those of a deploy bookmark only read it.
async fn unbuilt_packages(
    db: &DatabaseConnection,
    job: &Job,
    manifest: &Manifest,
) -> anyhow::Result<Vec<String>> {
    let base = "WITH earlier AS (
             SELECT CAST(j.job_key AS INTEGER) AS seq, j.commit_id, j.before_commit,
                    j.status = 'passed' OR j.effects_ready = 1 AS passed
             FROM sandbox_jobs own JOIN sandbox_jobs j
                 ON j.project_id = own.project_id AND j.kind = own.kind AND j.bookmark IS own.bookmark
                 AND j.target_system = own.target_system
                 AND CAST(j.job_key AS INTEGER) < CAST(own.job_key AS INTEGER)
             WHERE own.id = ?)
         SELECT CASE WHEN passed THEN commit_id ELSE before_commit END FROM earlier
         WHERE seq >= coalesce((SELECT max(seq) FROM earlier WHERE passed), -1)
         ORDER BY seq LIMIT 1";
    let base: Option<Option<String>> = scalar(db, base, [job.id.into()]).await?;
    let base = match base {
        None => return Ok(Vec::new()),
        // What the push itself changed.
        Some(commit) if commit.is_some() && commit == job.before_commit => return Ok(Vec::new()),
        // The first push of the bookmark: everything was new.
        Some(None) => None,
        Some(Some(commit)) => {
            saved_manifest_for_commit(db, job.project_id.as_str(), &commit).await?
        }
    };
    // Without an evaluation of the base, everything may have changed since.
    let changes = base.map(|base| compare(&base, manifest));
    let packages = packages_to_build(manifest, changes.as_deref(), &job.target_system, false);
    Ok(packages.into_iter().map(str::to_owned).collect())
}

/// What `job` builds of `manifest`, whoever runs it. `changes` are those since the revision that its
/// bookmark had before, if that was evaluated; without them everything is built. `effects` says whether
/// the runner may stage closures of effects.
pub(super) async fn plan_builds(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    changes: Option<&[FlakeChange]>,
    effects: bool,
) -> anyhow::Result<BuildPlan> {
    let system = job.target_system.as_str();
    let owned = |drvs: Vec<&str>| drvs.into_iter().map(str::to_owned).collect::<Vec<_>>();
    let mut plan = BuildPlan::default();
    match job.kind {
        JobKind::Trunk | JobKind::Deploy => {
            plan.packages = owned(packages_to_build(manifest, changes, system, false));
            let mut unbuilt = unbuilt_packages(&state.db, job, manifest).await?;
            unbuilt.retain(|drv| !plan.packages.contains(drv));
            if !unbuilt.is_empty() {
                plan.note = format!(
                    "Also building {} package(s) that changed before this push, as no build has passed since.\n",
                    unbuilt.len()
                );
                plan.packages.append(&mut unbuilt);
            }
            if effects {
                // Effects can share a derivation.
                for derivation in effects_of(manifest, system) {
                    if !plan.effects.iter().any(|known| known == derivation) {
                        plan.effects.push(derivation.to_owned());
                    }
                }
            }
            if job.kind == JobKind::Trunk {
                if project_caches_dev_shells(&state.db, &job.project_id).await? {
                    let all = packages_to_build(manifest, changes, system, true);
                    let shells = all
                        .into_iter()
                        .filter(|drv| !plan.packages.iter().any(|p| p == drv));
                    plan.dev_shells = owned(shells.collect());
                }
                plan.scip = scip_index::plan_builds(
                    state,
                    &job.project_id,
                    &job.commit_id,
                    system,
                    &manifest.outputs,
                )
                .await;
                plan.site = sites::plan_build(state, project, job, manifest, None).await?;
            }
        }
        JobKind::Proposal => return plan_proposal(state, project, job, manifest).await,
        JobKind::Reproducibility => {
            let kind = job.effect_name.as_deref().unwrap_or(PACKAGES);
            let last = ci_repro::last_checks(&state.db, &job.project_id, system, kind).await?;
            let mut due: Vec<(i64, &str)> = manifest
                .outputs
                .iter()
                .filter(|output| output.kind == kind && output.system.as_deref() == Some(system))
                .filter_map(|output| {
                    let checked = last.get(&output.name).copied().unwrap_or(0);
                    Some((checked, output.derivation.as_deref()?))
                })
                .collect();
            // Those that waited longest first, so that a run that ends early does not always leave out
            // the same ones.
            due.sort_unstable();
            for (_, derivation) in due {
                if !plan.packages.iter().any(|known| known == derivation) {
                    plan.packages.push(derivation.to_owned());
                }
            }
            if plan.packages.is_empty() {
                plan.note = format!("The flake has no {kind} for {system}.\n");
            }
        }
        // Also before the first package: whoever clears the build cache was promised that no other
        // one starts.
        JobKind::Cache
            if super::ci_runners::cache_jobs_held(&state.db, &job.project_id).await? =>
        {
            plan.note =
                "The build cache is about to be cleared. The next build of trunk adds the rest.\n"
                    .to_owned();
        }
        JobKind::Cache => {
            let mut missing =
                missing_from_cache(state, (&project.storage, project.id), job.into(), manifest)
                    .await?;
            if let Some(first) = missing.first() {
                // Should it take the job down, the next one starts with another.
                let storage = &project.storage;
                storage
                    .start_export(project.id, first, now_millis())
                    .await?;
            }
            let _ = writeln!(
                plan.note,
                "The binary cache lacks {} derivation(s) of trunk.",
                missing.len()
            );
            missing.truncate(MAX_CACHE_JOB);
            plan.packages = missing;
        }
        JobKind::Eval | JobKind::Scratch | JobKind::Effect => {}
    }
    Ok(plan)
}

/// What the build of a bookmark left besides its log.
#[derive(Default)]
pub(super) struct TrunkArtifacts {
    /// The store paths in the project's binary cache.
    pub(super) published: Vec<Published>,
    /// The exported closure of each effect, by its derivation. The files are moved.
    pub(super) effects: Vec<(String, PathBuf)>,
    pub(super) scip: Vec<ScipResult>,
    /// What became of the site or app that the plan had, and where its file is.
    pub(super) site: Option<(SiteExport, PathBuf)>,
}

/// What follows a trunk or deploy build that ended as `status`, on whichever runner: records the
/// outputs, stages the closures of effects, and stores the code index and the site. Gives the job's status,
/// and adds to its `log`. The effects are queued with the end of the job, see [`store_outcome`].
pub(super) async fn finish_trunk_job(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    status: CheckStatus,
    artifacts: TrunkArtifacts,
    log: &mut String,
) -> anyhow::Result<CheckStatus> {
    if status != CheckStatus::Passed {
        return Ok(status);
    }
    if job.kind == JobKind::Trunk {
        // A release of this commit can pin what is recorded here as package downloads.
        let commit = (&*job.commit_id, true);
        let held = (&*project.storage, project.id);
        let recorded = record_exports(held, commit, manifest, &[], &artifacts.published);
        if let Err(error) = recorded.await {
            let _ = writeln!(
                log,
                "\nNix binary cache: could not record the build's outputs: {error:#}"
            );
        }
        if !artifacts.scip.is_empty() {
            let lines = scip_index::ingest(
                state,
                &job.project_id,
                &job.commit_id,
                &job.target_system,
                artifacts.scip,
            )
            .await;
            let _ = write!(log, "\n{lines}");
        }
    }
    if has_eval_error(manifest, &job.target_system) {
        return Ok(CheckStatus::Failed);
    }
    // Else the end of the job could never be stored.
    super::ci_effects::effects_of(&manifest.outputs)?;
    for (derivation, closure) in &artifacts.effects {
        persist(|| {
            super::ci_effects::stage_effect_closure(
                state,
                &job.project_id,
                &job.commit_id,
                derivation,
                closure,
            )
        })
        .await
        .with_context(|| format!("Could not keep the closure of the effect {derivation}"))?;
    }
    let tried = sites::Tried::new();
    persist(async || {
        let site = artifacts.site.as_ref();
        Ok(sites::ingest(state, project, job, manifest, site, &tried).await?)
    })
    .await
    .context("Could not keep the site")?;
    Ok(CheckStatus::Passed)
}

/// What follows the check `job` of a proposal that ended as `status`, on whichever runner: stores the site,
/// which has no say in the status, and adds to the `log` why it couldn't.
pub(super) async fn finish_proposal_job(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    status: CheckStatus,
    site: Option<&(SiteExport, PathBuf)>,
    log: &mut String,
) {
    if status != CheckStatus::Passed {
        return;
    }
    let tried = sites::Tried::new();
    let kept =
        persist(async || Ok(sites::ingest(state, project, job, manifest, site, &tried).await?));
    if let Err(error) = kept.await {
        let reason = format!("The site could not be stored: {error:#}");
        let _ = write!(log, "\n\n{reason}");
        if let Err(error) = sites::store_failure(state, job, &reason).await {
            tracing::warn!(job = job.id, "could not say why a preview failed: {error}");
        }
    }
}

async fn run_flake(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let builds = job.builds_bookmark();
    let empty = Manifest::default();
    let mut log = String::new();
    let before = match job.before_commit.as_deref() {
        Some(commit) => match previous_manifest(state, runner, job, commit).await {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                log = format!(
                    "Could not evaluate the previous revision. Building all local packages.\n{error:#}\n"
                );
                None
            }
        },
        // Everything is new on a bookmark that did not exist.
        None => builds.then(Manifest::default),
    };
    // A deploy bookmark is as trusted as trunk, but its builds are not what others get.
    let access = if job.kind == JobKind::Trunk {
        CacheAccess::ReadWrite
    } else {
        CacheAccess::Read
    };
    if let Some(vm) = JobVm::start(state, runner, job, &job.commit_id, access, None).await? {
        let result = build_flake(state, runner, job, &vm, before.as_ref(), log).await;
        vm.close().await;
        return result;
    }
    let mut outcome = Outcome::no_flake();
    if builds {
        // The effects that an earlier commit scheduled end here.
        let id = job.project_id.storage_id();
        let snapshot = persist(async || Ok(state.registry.snapshot_by_id(id).await?)).await?;
        let (project, nothing) = (snapshot.project(), TrunkArtifacts::default());
        let log = &mut outcome.log;
        outcome.status =
            finish_trunk_job(state, project, job, &empty, outcome.status, nothing, log).await?;
    }
    let changes = before.map(|before| compare(&before, &empty));
    Ok(outcome.with_manifest(&empty, changes.as_deref())?)
}

/// Evaluates the flake in `vm`, and builds what changed since `before` if `job` builds.
async fn build_flake(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    vm: &JobVm,
    before: Option<&Manifest>,
    mut log: String,
) -> anyhow::Result<Outcome> {
    let (vm, project) = (&vm.guest, &vm.checkout.project);
    let builds = job.builds_bookmark();
    let manifest = match evaluate(vm).await {
        Ok((manifest, diagnostic)) => {
            log.push_str(&diagnostic);
            manifest
        }
        Err((status, error)) => {
            log.push_str(&error);
            let mut outcome = Outcome::without_manifest(status, log);
            // Checks still run if manifest evaluation fails for one output. Never guess a diff.
            if builds && status != CheckStatus::TimedOut {
                let checked = guest::check(vm, &[], true, None, None).await;
                super::ci_debug::capture_if_failed(state, job, vm, &checked).await;
                let _ = write!(outcome.log, "\n\nChecks:\n{}", checked.log);
                outcome.build_graph = checked.graph;
            }
            return Ok(outcome);
        }
    };
    let changes = before.map(|before| compare(before, &manifest));
    let (status, build_graph) = if builds {
        let changes = changes.as_deref();
        let plan = persist(|| plan_builds(state, project, job, &manifest, changes, true)).await?;
        log.push_str(&plan.note);
        build_bookmark(state, runner, vm, project, job, &manifest, &plan, &mut log).await?
    } else if has_eval_error(&manifest, &job.target_system) {
        (CheckStatus::Failed, None)
    } else {
        (CheckStatus::Passed, None)
    };
    let mut outcome = Outcome::without_manifest(status, log);
    outcome.build_graph = build_graph;
    Ok(outcome.with_manifest(&manifest, changes.as_deref())?)
}

/// Builds what `plan` says and runs the checks, then does what [`finish_trunk_job`] does. Gives the
/// status and the build graph.
async fn build_bookmark(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    plan: &BuildPlan,
    log: &mut String,
) -> anyhow::Result<(CheckStatus, Option<String>)> {
    let packages: Vec<&str> = plan.packages.iter().map(String::as_str).collect();
    let _ = writeln!(
        log,
        "Building {} changed {} derivation(s) and running flake checks.",
        packages.len(),
        job.target_system
    );
    let checked = guest::check(vm, &packages, true, None, None).await;
    super::ci_debug::capture_if_failed(state, job, vm, &checked).await;
    log.push_str(&checked.log);
    let mut status = checked.status;
    let mut artifacts = TrunkArtifacts::default();
    let files = tempfile::Builder::new()
        .prefix("trunk-")
        .tempdir_in(runner.machine.scratch())?;
    if status == CheckStatus::Passed {
        let mut publish = async |outputs: &[&str], log: &mut String| {
            let (lines, published) = publish_cache(runner, vm, project, outputs).await;
            log.push_str(&lines);
            artifacts.published.extend(published);
        };
        if job.kind == JobKind::Trunk && !packages.is_empty() {
            publish(&packages, log).await;
        }
        let limit = Duration::from_secs(JobLimits::default().optional_build_secs);
        for shell in &plan.dev_shells {
            // One export each: a shell whose closure is too large must not cost the packages theirs.
            match guest::build(vm, shell, limit).await {
                Ok(()) => publish(&[shell], log).await,
                Err(error) => {
                    let _ = writeln!(log, "\nThe default dev shell is not cached:\n{error:#}");
                }
            }
        }
        for build in &plan.scip {
            let file = files.path().join(&build.name);
            let index = guest::build_scip(vm, build, &file).await;
            artifacts.scip.push(ScipResult {
                build: build.clone(),
                index: index.map(|()| file).map_err(|error| format!("{error:#}")),
            });
        }
        for (index, effect) in plan.effects.iter().enumerate() {
            let file = files.path().join(format!("effect-{index}.tar"));
            if let Err(error) = guest::export_effect(vm, effect, &file).await {
                // Its push would deploy nothing, which nobody may take for a passed build.
                let _ = writeln!(log, "\nThe inputs of an effect do not build:\n{error:#}");
                status = CheckStatus::Failed;
                break;
            }
            artifacts.effects.push((effect.clone(), file));
        }
        if let Some(site) = &plan.site
            && status == CheckStatus::Passed
        {
            let file = files.path().join(SITE_FILE);
            artifacts.site = Some((guest::export_site(vm, site, &file).await, file));
        }
    }
    let status = finish_trunk_job(state, project, job, manifest, status, artifacts, log).await?;
    Ok((status, checked.graph))
}

/// Maximum changed packages built during a proposal check for closure & CVE diffing (§9),
/// keeping proposal check runtime bounded.
const MAX_PROPOSAL_PACKAGES: usize = 16;

/// The commit of trunk that the commit of `job` branched off, and what it evaluated to, if that is known.
pub(super) async fn impact_manifest(
    state: &AppState,
    project: &Project,
    job: &Job,
) -> Option<(String, Manifest)> {
    let snapshot = state.registry.snapshot(&project.key).await.ok()?;
    let commit = snapshot.resolve(&job.commit_id).await.ok()?;
    let base = impact_base(&snapshot, &commit).await.ok()?.hex();
    // Also of a job that runs again: it has the evaluation of its last run, which holds for the commit.
    let sql = "SELECT manifest FROM sandbox_jobs
               WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
                 AND status NOT IN ('error', 'superseded') AND manifest IS NOT NULL
               ORDER BY id DESC LIMIT 1";
    let of = [job.project_id.as_str().into(), base.as_str().into()];
    let saved: Option<String> = scalar(&state.db, sql, of).await.ok()?;
    Some((base, decode_stored_manifest(&saved?).ok()?))
}

/// What the check `job` of a proposal with `manifest` builds: the packages for its system that differ from
/// trunk's, in the order of the flake, and the site if the proposal changes it.
pub(super) async fn plan_proposal(
    state: &AppState,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
) -> anyhow::Result<BuildPlan> {
    let system = job.target_system.as_str();
    let base = impact_manifest(state, project, job).await;
    // Without the evaluation of the base, every package may have changed.
    let changes = (base.as_ref()).map(|(_, before)| compare(before, manifest));
    let changed: HashSet<&str> = packages_to_build(manifest, changes.as_deref(), system, false)
        .into_iter()
        .collect();
    let mut plan = BuildPlan::default();
    let mut skipped = Vec::new();
    for output in &manifest.outputs {
        let Some(drv) = output.derivation.as_deref() else {
            continue;
        };
        if output.kind != PACKAGES
            || !changed.contains(drv)
            || plan.packages.iter().any(|known| known == drv)
        {
            continue;
        }
        if plan.packages.len() < MAX_PROPOSAL_PACKAGES {
            plan.packages.push(drv.to_owned());
        } else {
            skipped.push(output.name.as_str());
        }
    }
    if !skipped.is_empty() {
        plan.note = format!(
            "Not built, as a check builds at most {MAX_PROPOSAL_PACKAGES} changed packages: {}\n",
            skipped.join(", ")
        );
    }
    plan.site = sites::plan_build(state, project, job, manifest, base.as_ref()).await?;
    Ok(plan)
}

/// Stores the runtime closures of packages that a proposal check built, from what
/// `playpen-nix-closure-snapshot` printed. `packages` has the derivation, name and system of each
/// ([`Manifest::packages`]). Nothing goes to the binary cache.
pub(super) async fn record_proposal_snapshots(
    project: &Project,
    commit: &str,
    packages: &[(String, String, String)],
    snapshots: &[u8],
) -> anyhow::Result<()> {
    #[derive(serde::Deserialize)]
    struct Entry {
        deriver: Option<String>,
        snapshot: ClosureSnapshot,
    }
    #[derive(serde::Deserialize)]
    struct Payload {
        snapshots: Vec<Entry>,
    }
    let payload: Payload =
        serde_json::from_slice(snapshots).context("The closures of the packages are malformed")?;
    let mut rows = Vec::new();
    for (drv, attr, system) in packages {
        let entries = payload.snapshots.iter();
        let entry = entries
            .filter(|entry| entry.deriver.as_deref() == Some(drv))
            .find(|entry| is_main_output(drv, &entry.snapshot.path));
        let Some(entry) = entry else { continue };
        let json = entry
            .snapshot
            .to_json()
            .context("The closure of a package is too large")?;
        // Checked like any other: the project's code may have written it.
        ClosureSnapshot::parse(&json)?;
        rows.push((attr.clone(), system.clone(), json));
    }
    if rows.is_empty() {
        return Ok(());
    }
    project
        .storage
        .record_closure_snapshots(project.id, commit, &rows, now_millis())
        .await?;
    Ok(())
}

/// The newest manifest that a finished job of `project` saved for `commit`, whichever image evaluated it.
pub(super) async fn saved_manifest_for_commit(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
) -> anyhow::Result<Option<Manifest>> {
    saved_manifest(db, project, commit, None).await
}

/// Like [`saved_manifest_for_commit`], but only one of the guest image `image`, if that is given. It
/// depends on nothing else, so it equals what a new evaluation would give, whether or not the
/// job's builds then passed. A job that ended in an error may have had a broken guest, so its
/// manifest does not count. One of a deploy bookmark comes last, as effects can differ by bookmark.
async fn saved_manifest(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
    image: Option<&str>,
) -> anyhow::Result<Option<Manifest>> {
    let json: Option<String> = scalar(
        db,
        "SELECT manifest FROM sandbox_jobs
         WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval', 'deploy')
         AND status IN ('passed', 'failed', 'timed_out') AND image_id IS coalesce(?, image_id)
         AND manifest IS NOT NULL
         ORDER BY kind = 'deploy', id DESC LIMIT 1",
        [project.into(), commit.into(), image.into()],
    )
    .await?;
    let manifest = json.map(|json| decode_stored_manifest(&json)).transpose();
    manifest.context("Could not read the saved evaluation")
}

/// The manifest of `commit` of `project`, the revision before the one a job builds: the saved one if
/// there is one, else a new evaluation.
async fn previous_manifest(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    commit: &str,
) -> anyhow::Result<Manifest> {
    let image = runner.machine.image_id();
    let project = job.project_id.as_str();
    if let Some(saved) = saved_manifest(&state.db, project, commit, Some(image)).await? {
        return Ok(saved);
    }
    // It has the same mount path as the new revision, as the path participates in Nix identities. And the
    // same bookmark, or effects would seem to change with the branch.
    let access = CacheAccess::Read;
    let Some(vm) = JobVm::start(state, runner, job, commit, access, None).await? else {
        return Ok(Manifest::default());
    };
    let evaluated = evaluate(&vm.guest).await;
    vm.close().await;
    let (manifest, _) = evaluated.map_err(|(_, log)| anyhow!(log))?;
    Ok(manifest)
}

/// Evaluates the flake in `vm`: the manifest and the diagnostics.
pub(super) async fn evaluate(
    vm: &PreparedGuest,
) -> Result<(Manifest, String), (CheckStatus, String)> {
    let (bytes, diagnostic, duration_ms, peak_rss_bytes) = guest::evaluate(vm).await?;
    match parse_manifest(&bytes) {
        Ok(mut manifest) => {
            manifest.set_cost(Some(duration_ms), peak_rss_bytes);
            Ok((manifest, diagnostic))
        }
        Err(error) => Err((
            CheckStatus::Error,
            ci::with_detail(format!("{error:#}"), &diagnostic),
        )),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::server::proposals::rows::project_id;
    use crate::tests::create_project;
    use crate::tests::fixture::ProjectFixture;

    /// The tables other rows of `sandbox_jobs` refer to.
    pub(in crate::server) async fn database() -> DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(
            "CREATE TABLE users (id TEXT PRIMARY KEY);
             CREATE TABLE projects (id TEXT PRIMARY KEY);
             CREATE TABLE proposals (id TEXT PRIMARY KEY);
             INSERT INTO projects VALUES ('one'), ('two')",
        )
        .await
        .unwrap();
        db
    }

    #[tokio::test]
    async fn only_a_finished_evaluation_by_the_same_image_is_reused() {
        let db = database().await;
        db.execute_unprepared(&SCHEMA.join(";")).await.unwrap();
        let saved = async |project: &str, commit: &str| {
            let saved = saved_manifest(&db, project, commit, Some("image")).await;
            saved.unwrap().is_some()
        };
        let evaluated = serde_json::to_string(&Manifest::default()).unwrap();
        // The kind and status of a job, its image, and whether it has a manifest: whether it counts.
        for (index, (kind, status, image, manifest, counts)) in [
            ("trunk", "passed", Some("image"), true, true),
            ("trunk", "failed", Some("image"), true, true),
            ("trunk", "timed_out", Some("image"), true, true),
            ("eval", "passed", Some("image"), true, true),
            ("trunk", "passed", Some("other"), true, false),
            ("trunk", "passed", None, true, false),
            ("trunk", "failed", None, false, false),
            ("eval", "timed_out", Some("image"), false, false),
            ("trunk", "error", Some("image"), true, false),
            ("trunk", "queued", Some("image"), true, false),
            ("trunk", "running", Some("image"), true, false),
            ("proposal", "passed", Some("image"), true, false),
            ("deploy", "passed", Some("image"), true, true),
        ]
        .into_iter()
        .enumerate()
        {
            let commit = format!("commit-{index}");
            db.execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, image_id, manifest)
                 VALUES ('one', ?1, ?2, ?2, ?3, ?4, ?5)",
                [
                    kind.into(),
                    commit.as_str().into(),
                    status.into(),
                    image.into(),
                    manifest.then_some(evaluated.as_str()).into(),
                ],
            ))
            .await
            .unwrap();
            assert_eq!(saved("one", &commit).await, counts, "{index}");
            assert!(!saved("two", &commit).await, "{index}");
        }
        assert!(!saved("one", "commit").await);
    }

    #[tokio::test]
    async fn proposal_evaluations_leave_the_queue_to_page_visits() {
        let f = crate::tests::fixture::ProjectFixture::new("alice/evals").await;
        let db = &f.state.db;
        let project = project_id(&*f.project().await);
        let queue = async |commit: String, proposal: Option<i32>| {
            queue_evaluation(db, &project, &commit, proposal, true)
                .await
                .unwrap()
        };
        let cap = i32::try_from(MAX_QUEUED_EVALUATIONS).unwrap();
        for n in 0..=cap {
            assert!(queue(format!("tip-{n}"), Some(n)).await);
        }
        assert!(!queue("tip-0".into(), None).await, "already queued");
        for n in 0..cap {
            assert!(queue(format!("visit-{n}"), None).await);
        }
        assert!(!queue("visit-more".into(), None).await, "full");
        assert!(queue("tip-more".into(), Some(1)).await);
    }

    #[tokio::test]
    async fn a_job_finds_a_project_that_another_process_moved() {
        let f = ProjectFixture::new("alice/props").await;
        let commit = f.push_files(&[("a.txt", "a\n")]).await;
        let id = project_id(&*f.project().await);
        let other = f
            .store
            .state(crate::server::project::Limits::default())
            .await;
        let commit = hex::encode(commit);
        ci::export_source(&other, &id, &commit).await.unwrap();
        f.relocate("alice/old").await;
        create_project(&f.app, f.path).await;
        let checkout = ci::export_source(&other, &id, &commit).await.unwrap();
        assert_eq!(checkout.project.key.as_str(), "alice/old");
    }

    #[tokio::test]
    async fn this_server_takes_the_jobs_of_its_own_system_and_no_job_that_crashed_it_twice() {
        let f = crate::tests::fixture::ProjectFixture::new("alice/local").await;
        let project = project_id(&*f.project().await);
        let db = &f.state.db;
        queue_trunk(db, &project, 1, "main", None, "00", true)
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
             SELECT id, 'trunk', '2', '00', 'riscv64-linux' FROM projects",
        )
        .await
        .unwrap();
        for attempt in 1..=MAX_ATTEMPTS {
            let job = claim_next(db).await.unwrap().unwrap();
            assert_eq!(
                (&*job.target_system, job.attempt),
                (local_system(), attempt)
            );
            assert!(claim_next(db).await.unwrap().is_none());
            // The server stops while the job runs.
            recover(db).await.unwrap();
        }
        assert!(claim_next(db).await.unwrap().is_none());
        let ended = statement("SELECT log FROM sandbox_jobs WHERE status = 'error'", []);
        let ended = db.query_one_raw(ended).await.unwrap().unwrap();
        let log: String = ended.try_get_by_index(0).unwrap();
        assert!(log.contains("not retried"), "{log}");
    }

    #[tokio::test]
    async fn multi_system_fanout_queues_jobs_for_all_enabled_runner_architectures() {
        let f = crate::tests::fixture::ProjectFixture::new("alice/multiarch").await;
        let project_id = project_id(&*f.project().await);
        super::super::ci_runners::create_runner(
            &f.state.db,
            None,
            "hetzner-arm-1",
            &["aarch64-linux".into()],
            &[],
            2,
            f.dave.user.id.as_str(),
        )
        .await
        .unwrap();

        queue_trunk(
            &f.state.db,
            &project_id,
            7,
            "main",
            None,
            "0000000000000000000000000000000000000007",
            true,
        )
        .await
        .unwrap();

        #[derive(FromQueryResult)]
        struct JobRow {
            job_key: String,
            target_system: String,
        }
        let rows = JobRow::find_by_statement(statement(
            "SELECT job_key, target_system FROM sandbox_jobs
             WHERE project_id = ? AND kind = 'trunk' ORDER BY target_system",
            [project_id.as_str().into()],
        ))
        .all(&f.state.db)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].target_system, "aarch64-linux");
        assert_eq!(rows[0].job_key, "7:aarch64-linux");
        assert_eq!(rows[1].target_system, "x86_64-linux");
        assert_eq!(rows[1].job_key, "7");
    }
}
