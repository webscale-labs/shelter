//! Durable jobs for exact published refs and on-demand Flake page evaluation.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::sea_query::StringLen;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, TransactionTrait as _};
use shelter_proto::runner::{
    BuildPlan, CacheAttempt, JobLimits, ReproOutcome, ReproStatus, RunnerFileKind,
};
use treat::assets::sqlx::{self, SqliteConnection};
use treat::extract::Extract;

use super::ci::guest::{self, PreparedGuest};
use super::ci::{self, CacheAccess, CheckStatus, Runner};
use super::ci_effects::immediate;
use super::ci_graph::BuildGraph;
use super::ci_repro::{self, Rebuilt};
use super::ci_shelter_pins::{OutputAudience, require_ci_output};
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::built_closures;
use crate::server::ci_cve::{ProposalCves, proposal_cves};
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_diff::{self, LockFileDiff};
use crate::server::nix_cache::{self, Bundle};
use crate::server::nix_diff::{
    ClosureDiff, ClosureSnapshot, ClosureSnapshotView, OutputClosureDiff,
};
use crate::server::nix_drv_diff::{ChangedInput, Changes, DrvDiff, DrvGraph, DrvSnapshot};
use crate::server::nix_nixos_diff::{NixosHostDiff, NixosSummary};
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::query::statement;
use crate::server::reads::{self, FlakeFile, project_path};
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;
use crate::server::scip_index::{self, ScipResult};
use crate::server::secrets::{self, SecretUse};
use crate::server::storage::{
    BuildArtifact, CacheCleanup, CacheRoots, ProjectId as StorageProjectId, ProjectPath, Storage,
    now_millis,
};
use crate::server::subprojects::is_wiki;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

/// The flake output kind CI builds.
const PACKAGES: &str = "packages";
const EFFECTS: &str = "effects";
/// Indices of the project's code.
const SCIP: &str = "scip";
/// Default devShell kind cached automatically on trunk when `projects.cache_dev_shells` is enabled.
const DEV_SHELLS: &str = "devShells";
/// The system whose jobs have no suffix in their `job_key`, as those from before other systems.
const BUILD_SYSTEM: &str = "x86_64-linux";
const MAX_OUTPUTS: usize = 1024;
/// The outputs of one derivation.
const MAX_DRV_OUTPUTS: usize = 64;
/// The end of the reason why a package is not in the binary cache.
const MAX_EXPORT_ERROR_BYTES: usize = 2048;
/// The derivations that one cache job adds. Another job takes the rest.
const MAX_CACHE_JOB: usize = 64;
/// How many cache jobs in a row may come to nothing before no other follows them.
const MAX_CACHE_FAILURES: i64 = 3;
/// How often the server looks for packages of trunk that no job is about to add to the binary cache.
const CACHE_SCAN_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// How often a job's end is stored as it is, before the job may end as an error instead.
const STORE_TRIES: u32 = 6;
/// The first pause between two tries, and the longest one.
const STORE_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });
const MAX_STORE_PAUSE: Duration = Duration::from_secs(30);
/// How often a job of this server looks whether its project is still there.
const GONE_INTERVAL: Duration = Duration::from_secs(2);
/// The JSON of all derivation diffs of one [`compare`].
const MAX_DRV_DIFF_BYTES: usize = 1 << 20;

/// Native Nix system of this server's in-process runner.
pub(super) fn local_system() -> &'static str {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "aarch64-linux"
    }
    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    {
        BUILD_SYSTEM
    }
}
const MAX_DESCRIPTION_BYTES: usize = 4096;
const MAX_OUTPUT_ERROR_BYTES: usize = 512;
/// Page visits cannot occupy an unlimited fraction of the queue. Push jobs are not dropped.
const MAX_QUEUED_EVALUATIONS: i64 = 32;

/// `AUTOINCREMENT`, since snapshots of VMs, debug tokens, live output, and certificates name a job by
/// its ID: that of a deleted job must never become another one's.
const SANDBOX_JOBS_DDL: &str = "CREATE TABLE IF NOT EXISTS sandbox_jobs (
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
     effect_cert_key TEXT,
     cache_failures INTEGER NOT NULL DEFAULT 0,
     UNIQUE (project_id, kind, job_key)
 )";

/// Every column of [`SANDBOX_JOBS_DDL`].
const JOB_COLUMNS: &[&str] = &[
    "id",
    "project_id",
    "kind",
    "job_key",
    "commit_id",
    "before_commit",
    "proposal_id",
    "proposal_number",
    "status",
    "manifest",
    "changes",
    "log",
    "image_id",
    "build_graph",
    "eval_stats",
    "target_system",
    "runner_id",
    "lease_token_hash",
    "lease_expires_at",
    "attempt",
    "earlier_attempts",
    "bookmark",
    "effect_name",
    "no_supersede",
    "result_json",
    "effect_cert_issued_attempt",
    "effect_trigger",
    "trunk_seq",
    "effect_hosts",
    "effect_timeout_secs",
    "effect_derivation",
    "effects_ready",
    "finished_at",
    // Whether the runner said that it has the job. Before that, it did nothing with it.
    "lease_confirmed",
    // The public key that has the certificate of `effect_cert_issued_attempt`.
    "effect_cert_key",
    // The additions to the binary cache in a row that came to nothing, with this one once it is over.
    "cache_failures",
];

pub(super) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(SANDBOX_JOBS_DDL, [])).await?;

    #[derive(FromQueryResult)]
    struct Column {
        name: String,
    }
    let columns = async |table: &str| -> Result<Vec<String>, DbErr> {
        let columns = Column::find_by_statement(statement(
            "SELECT name FROM pragma_table_info(?)",
            [table.into()],
        ));
        Ok(columns.all(db).await?.into_iter().map(|c| c.name).collect())
    };

    // An older table lacks columns, its CHECK constraints refuse the newer kinds and statuses, or it
    // gives the IDs of deleted jobs to new ones.
    let old = columns("sandbox_jobs").await?;
    let current = super::db::table_sql(db, "sandbox_jobs").await?;
    let complete = JOB_COLUMNS
        .iter()
        .all(|column| old.iter().any(|name| name == column))
        && ["'deploy'", "'cache'", "'superseded'", "AUTOINCREMENT"]
            .iter()
            .all(|value| current.contains(value));
    if !complete {
        super::db::rebuild_table(
            db,
            "sandbox_jobs",
            SANDBOX_JOBS_DDL,
            JOB_COLUMNS,
            &[
                ("ci_debug_snapshots", "job_id"),
                ("ci_debug_tokens", "job_id"),
                ("ci_debug_sessions", "job_id"),
                ("secret_audit_events", "job_id"),
                ("shelter_scratch_runs", "job_id"),
            ],
        )
        .await?;
    }

    for index in [
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_queued ON sandbox_jobs (kind, id) WHERE status = 'queued'",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_commit ON sandbox_jobs (project_id, commit_id, kind, id)",
        // A project's newest evaluations, without reading the manifests of all.
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_evaluated ON sandbox_jobs (project_id, target_system, id) WHERE kind = 'trunk' AND manifest IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_proposal ON sandbox_jobs (proposal_id, commit_id, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_bookmark ON sandbox_jobs (project_id, bookmark, kind, status, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_lease ON sandbox_jobs (status, lease_expires_at) WHERE status = 'running'",
    ] {
        db.execute_raw(statement(index, [])).await?;
    }
    // Older servers stored a derivation's diff once for each output that names it, up to many MiB.
    db.execute_raw(statement(
        "UPDATE sandbox_jobs SET changes = (
             SELECT json_group_array(json_remove(change.value, '$.drvDiff'))
             FROM json_each(sandbox_jobs.changes) change)
         WHERE octet_length(changes) > ?",
        [saturating_i64(4 * MAX_DRV_DIFF_BYTES).into()],
    ))
    .await?;
    Ok(())
}

/// How often a job is started again after a server or a runner disappeared with it.
pub(super) const MAX_ATTEMPTS: i64 = 2;

/// Ends or requeues the jobs that ran in this server's process when it stopped. Those of remote runners
/// go on: their leases end if their runners are gone too.
pub(super) async fn recover(db: &DatabaseConnection) -> Result<(), DbErr> {
    // An effect may have changed something already, and a job that was running at every crash may
    // be what causes them.
    db.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'error', finished_at = ?, cache_failures = cache_failures + (kind = 'cache'),
             log = CASE kind WHEN 'effect'
                 THEN COALESCE(log, '') || '\nInterrupted by a server restart. Effects are not run again by themselves.'
                 ELSE 'The server stopped twice while this job ran; not retried.' END
         WHERE status = 'running' AND runner_id IS NULL AND (kind = 'effect' OR attempt - earlier_attempts >= ?)",
        [now_millis().into(), MAX_ATTEMPTS.into()],
    ))
    .await?;
    db.execute_raw(statement(
        "UPDATE sandbox_jobs SET status = 'queued', log = NULL
         WHERE status = 'running' AND runner_id IS NULL",
        [],
    ))
    .await?;
    Ok(())
}

/// Queues the build of `after`, the new tip of the default bookmark, for every system that has a runner.
/// `local` says whether this server runs jobs itself.
pub(crate) async fn queue_trunk(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    seq: u64,
    before: Option<&str>,
    after: &str,
    local: bool,
) -> Result<(), DbErr> {
    let systems = super::ci_runners::eligible_systems_conn(tx, project, local).await?;
    for system in systems {
        let job_key = if system == BUILD_SYSTEM {
            seq.to_string()
        } else {
            format!("{seq}:{system}")
        };
        tx.execute_raw(statement(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, before_commit, commit_id, target_system)
             VALUES (?, 'trunk', ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project.to_string().into(),
                job_key.into(),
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
#[allow(clippy::too_many_arguments)]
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
        let job_key = if system == BUILD_SYSTEM {
            run.key.clone()
        } else {
            format!("{}:{system}", run.key)
        };
        db.execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, proposal_id, proposal_number, commit_id, before_commit, target_system)
             VALUES (?, 'proposal', ?, ?, ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                run.project.as_str().into(),
                job_key.into(),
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

/// Queues an evaluation of `commit`, unless a job has evaluated it or will. Returns whether it did.
///
/// `proposal` is the number of the proposal whose tip it is, or `None` for a page visit. Page visits
/// run first, and only they are refused when the queue is full. The row's `proposal_id` stays empty:
/// it marks the jobs that run a proposal's checks.
/// Deletes the queued evaluation `job` if the SQL condition `abandoned` still holds for it, and queues it
/// for another system if one has a runner. Without the row, a visit to its page can queue it again.
pub(super) async fn move_evaluation(
    state: &AppState,
    job: &Job,
    abandoned: &str,
) -> Result<bool, DbErr> {
    let local = state.ci.is_some();
    let (project, commit) = (&job.project_id, &job.commit_id);
    let txn = state.db.begin_with_options(immediate()).await?;
    let sql = format!("DELETE FROM sandbox_jobs AS j WHERE id = ? AND {abandoned}");
    let deleted = txn.execute_raw(statement(sql, [job.id.into()])).await?;
    if deleted.rows_affected() == 0 {
        return Ok(false);
    }
    let systems = super::ci_runners::eligible_systems_conn(&txn, project, local).await?;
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

async fn queue_evaluation(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
    proposal: Option<i32>,
    local: bool,
) -> Result<bool, DbErr> {
    let mut systems = super::ci_runners::eligible_systems_conn(db, project, local).await?;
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

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug)]
pub enum EvaluationStatus {
    Disabled,
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Error,
}

impl From<CheckStatus> for EvaluationStatus {
    fn from(value: CheckStatus) -> Self {
        match value {
            CheckStatus::Queued => Self::Queued,
            CheckStatus::Running => Self::Running,
            CheckStatus::Passed => Self::Passed,
            CheckStatus::Failed => Self::Failed,
            CheckStatus::TimedOut => Self::TimedOut,
            CheckStatus::Error => Self::Error,
        }
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EvalStatus {
    #[default]
    Complete,
    Partial,
}

#[treat::schema]
pub struct FlakeOutput {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub derivation: Option<String>,
    /// Apps do not have a derivation; their evaluated program identifies the output.
    pub fingerprint: Option<String>,
    /// Per-output evaluation error when partial evaluation recorded a failure for this cell.
    pub error: Option<String>,
    /// Store path published to the project's binary cache for this exact commit, if built.
    pub cached_store_path: Option<String>,
    /// NAR size in bytes of the cached top-level output, if published.
    pub cached_nar_size: Option<i64>,
    /// Total runtime closure size in bytes, when a closure snapshot was recorded.
    pub closure_size: Option<i64>,
    /// Number of store paths in the runtime closure, when recorded.
    pub closure_paths: Option<i64>,
    /// Why the project's binary cache lacks it, when the last try to add it failed.
    pub cache_error: Option<String>,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Removed,
}

#[treat::schema]
pub struct FlakeChange {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub change: Change,
    pub closure_diff: Option<ClosureDiff>,
    pub drv_diff: Option<DrvDiff>,
    /// Why there is no `drv_diff` although the derivation changed: another output has the same one,
    /// or there are too many.
    pub drv_diff_note: Option<String>,
}

/// Whether CI builds the output `kind` for `target_system`.
fn is_built(
    kind: &str,
    name: &str,
    system: Option<&str>,
    target_system: &str,
    cache_dev_shells: bool,
) -> bool {
    system == Some(target_system)
        && (kind == PACKAGES || (cache_dev_shells && kind == DEV_SHELLS && name == "default"))
}

/// What Nix did to evaluate a revision.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalStats {
    pub allocated_bytes: i64,
    pub thunks: i64,
    pub function_calls: i64,
    pub duration_ms: Option<i64>,
    pub peak_rss_bytes: Option<i64>,
}

impl EvalStats {
    /// The stats a guest reported. The guest ran project code, so anything but counts that a browser
    /// can represent is dropped.
    fn from_guest(stats: &serde_json::Value) -> Option<Self> {
        const MAX: i64 = (1 << 53) - 1;
        let count = |name| {
            let count = stats.get(name)?.as_i64()?;
            (0..=MAX).contains(&count).then_some(count)
        };
        Some(Self {
            allocated_bytes: count("allocated_bytes")?,
            thunks: count("thunks")?,
            function_calls: count("function_calls")?,
            duration_ms: count("duration_ms"),
            peak_rss_bytes: count("peak_rss_bytes"),
        })
    }
}

#[derive(Default, serde::Serialize)]
pub(super) struct Manifest {
    pub(super) description: Option<String>,
    pub(super) eval_status: EvalStatus,
    pub(super) outputs: Vec<FlakeOutput>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) drvs: BTreeMap<String, DrvSnapshot>,
    /// The names and store paths of the outputs of each package and dev shell, by derivation. A path is
    /// `None` if Nix doesn't know it before the build. Older images say nothing here.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    drv_outputs: BTreeMap<String, BTreeMap<String, Option<String>>>,
    /// What the outputs are built from, to explain a rebuild.
    #[serde(default, skip_serializing_if = "DrvGraph::is_empty")]
    graph: DrvGraph,
    /// Bounded semantic NixOS summaries keyed by `nixosConfigurations.<host>` name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) nixos_summaries: BTreeMap<String, NixosSummary>,
    /// Stored in `sandbox_jobs.eval_stats`, not in the manifest. `None` for a partial evaluation: it
    /// did less work, which would look like an improvement.
    #[serde(skip)]
    stats: Option<EvalStats>,
}

impl Manifest {
    /// The derivation, name and system of every package.
    pub(super) fn packages(&self) -> Vec<(String, String, String)> {
        let packages = self.outputs.iter().filter(|output| output.kind == PACKAGES);
        packages
            .filter_map(|output| {
                let derivation = output.derivation.clone()?;
                Some((derivation, output.name.clone(), output.system.clone()?))
            })
            .collect()
    }

    /// The store paths of all outputs of `derivation`, if the manifest says them.
    fn outputs_of(&self, derivation: &str) -> Option<Vec<String>> {
        self.drv_outputs
            .get(derivation)?
            .values()
            .cloned()
            .collect()
    }

    /// The store path of `derivation` that stands for the package: `out`, or the first by name if it has
    /// none. `None` if the manifest doesn't say.
    fn main_output(&self, derivation: &str) -> Option<&str> {
        let outputs = self.drv_outputs.get(derivation)?;
        let main = outputs.get("out").or_else(|| outputs.values().next())?;
        main.as_deref()
    }

    /// Adds what the host measured of the evaluation.
    pub(super) fn set_cost(&mut self, duration_ms: Option<u64>, peak_rss_bytes: Option<u64>) {
        if let Some(stats) = &mut self.stats {
            stats.duration_ms = duration_ms.and_then(|ms| i64::try_from(ms).ok());
            stats.peak_rss_bytes = peak_rss_bytes.and_then(|bytes| i64::try_from(bytes).ok());
        }
    }

    /// The value of `sandbox_jobs.eval_stats`.
    pub(super) fn stats_json(&self) -> Option<String> {
        self.stats
            .and_then(|stats| serde_json::to_string(&stats).ok())
    }
}

/// Deserialization wire struct that stays backward-compatible with manifests written before
/// `eval_status`, per-output `error`, `drvs`, and `nixosSummary` snapshot fields existed.
#[derive(Default, serde::Deserialize)]
struct RawManifest {
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    eval_status: EvalStatus,
    #[serde(default)]
    outputs: Vec<RawFlakeOutput>,
    #[serde(default)]
    drvs: BTreeMap<String, DrvSnapshot>,
    #[serde(default)]
    drv_outputs: BTreeMap<String, BTreeMap<String, Option<String>>>,
    #[serde(default)]
    graph: DrvGraph,
    #[serde(default)]
    nixos_summaries: BTreeMap<String, NixosSummary>,
    #[serde(default)]
    stats: Option<serde_json::Value>,
}

#[derive(serde::Deserialize)]
struct RawFlakeOutput {
    kind: String,
    #[serde(default)]
    system: Option<String>,
    name: String,
    #[serde(default)]
    derivation: Option<String>,
    #[serde(default)]
    fingerprint: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, rename = "nixosSummary")]
    nixos_summary: Option<NixosSummary>,
}

impl From<RawManifest> for Manifest {
    fn from(raw: RawManifest) -> Self {
        let mut nixos_summaries = raw.nixos_summaries;
        let outputs: Vec<FlakeOutput> = raw
            .outputs
            .into_iter()
            .map(|o| {
                if o.kind == "nixosConfigurations"
                    && let Some(summary) = o.nixos_summary
                {
                    nixos_summaries.insert(o.name.clone(), summary);
                }
                FlakeOutput {
                    kind: o.kind,
                    system: o.system,
                    name: o.name,
                    derivation: o.derivation,
                    fingerprint: o.fingerprint,
                    error: o.error,
                    cached_store_path: None,
                    cached_nar_size: None,
                    closure_size: None,
                    closure_paths: None,
                    cache_error: None,
                }
            })
            .collect();
        let eval_status = if outputs.iter().any(|o| o.error.is_some()) {
            EvalStatus::Partial
        } else {
            raw.eval_status
        };
        let stats = match eval_status {
            EvalStatus::Complete => raw.stats.as_ref().and_then(EvalStats::from_guest),
            EvalStatus::Partial => None,
        };
        Self {
            description: raw.description,
            eval_status,
            outputs,
            drvs: raw.drvs,
            drv_outputs: raw.drv_outputs,
            graph: raw.graph,
            nixos_summaries,
            stats,
        }
    }
}

/// Reads `sandbox_jobs.changes`: [`FlakeChange`]s, of which older jobs stored fewer fields.
pub(super) fn stored_changes(json: &str) -> Result<Vec<FlakeChange>, serde_json::Error> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct StoredChange {
        kind: String,
        system: Option<String>,
        name: String,
        change: Change,
        #[serde(default)]
        drv_diff: Option<serde_json::Value>,
        #[serde(default)]
        drv_diff_note: Option<String>,
    }
    let changes: Vec<StoredChange> = serde_json::from_str(json)?;
    changes
        .into_iter()
        .map(|item| {
            let drv_diff = item.drv_diff.map(|mut diff| {
                if let Some(diff) = diff.as_object_mut() {
                    diff.entry("causalChain")
                        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
                }
                serde_json::from_value::<DrvDiff>(diff)
            });
            Ok(FlakeChange {
                kind: item.kind,
                system: item.system,
                name: item.name,
                change: item.change,
                closure_diff: None,
                drv_diff: drv_diff.transpose()?,
                drv_diff_note: item.drv_diff_note,
            })
        })
        .collect()
}

pub(super) fn decode_stored_manifest(json: &str) -> Result<Manifest, serde_json::Error> {
    serde_json::from_str::<RawManifest>(json).map(Manifest::from)
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct SystemRunStatus {
    pub job_id: i64,
    pub system: String,
    pub status: EvaluationStatus,
    pub runner_name: Option<String>,
}

#[treat::schema]
pub struct FlakeEvaluation {
    pub status: EvaluationStatus,
    pub eval_status: EvalStatus,
    pub description: Option<String>,
    pub outputs: Vec<FlakeOutput>,
    /// Null for on-demand evaluation or if the old tree could not be evaluated.
    pub changes: Option<Vec<FlakeChange>>,
    pub log: Option<String>,
    pub graph: Option<BuildGraph>,
    /// Per-system execution status and runner attribution for this commit.
    pub system_runs: Vec<SystemRunStatus>,
    /// Only the status is there, as the rest can show inputs that the viewer can't read. `log` says so.
    pub output_hidden: bool,
    /// The viewer may start the checks again, as this is trunk ([`run_trunk_checks`]).
    pub can_run_checks: bool,
    /// The jobs that were to add the rest of the packages to the binary cache, and came to nothing.
    pub cache_failures: Vec<CacheJobFailure>,
}

/// A job that added nothing to the binary cache.
#[treat::schema]
pub struct CacheJobFailure {
    pub system: String,
    pub log: String,
}

impl FlakeEvaluation {
    fn empty(status: EvaluationStatus, log: Option<String>) -> Self {
        Self {
            status,
            eval_status: EvalStatus::Complete,
            log,
            description: None,
            outputs: Vec::new(),
            changes: None,
            graph: None,
            system_runs: Vec::new(),
            output_hidden: false,
            can_run_checks: false,
            cache_failures: Vec::new(),
        }
    }
}

#[derive(FromQueryResult)]
struct StoredEvaluation {
    status: CheckStatus,
    before_commit: Option<String>,
    manifest: Option<String>,
    changes: Option<String>,
    log: Option<String>,
    build_graph: Option<String>,
}

/// The key embeds the evaluator version: bump `fetch-v1` to retry evaluations that failed under
/// an older evaluator. Successful manifests and the history of push jobs remain valid.
fn evaluation_key(commit: &str) -> String {
    format!("fetch-v1:{commit}")
}

/// The exact revision a Flake page shows.
struct Revision {
    path: ProjectPath,
    project_id: ProjectId,
    commit: String,
    id: CommitId,
}

impl Revision {
    async fn resolve(state: &AppState, path: &str, commit: String) -> ApiResult<Self> {
        let path = project_path(path)?;
        let project = state.registry.get(&path).await?;
        let project_id = crate::server::proposals::rows::project_id(&project);
        let invalid = || ApiError::bad_request("bad_commit_id", "Invalid flake evaluation commit");
        if commit.len() != 2 * project.id_len() || commit.bytes().any(|c| c.is_ascii_uppercase()) {
            return Err(invalid());
        }
        let id = CommitId::try_from_hex(&commit).ok_or_else(invalid)?;
        Ok(Self {
            path,
            project_id,
            commit,
            id,
        })
    }

    /// Why `viewer` may not see what jobs for `commit` of the project gave.
    async fn refusal(
        &self,
        state: &AppState,
        viewer: &UserId,
        commit: &str,
    ) -> ApiResult<Option<String>> {
        OutputAudience::of(state, &self.project_id, commit)
            .await?
            .refusal(&state.db, Some(viewer))
            .await
    }

    /// The recorded evaluation as `viewer` may see it: at least its status.
    async fn recorded(
        &self,
        state: &AppState,
        viewer: &UserId,
    ) -> ApiResult<Option<FlakeEvaluation>> {
        // The build of a system whose last runner is gone says less than any other.
        let sql = format!(
            "SELECT status, before_commit, manifest, changes, log, build_graph FROM sandbox_jobs j
             WHERE project_id = ? AND commit_id = ?
             AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ? OR status = 'passed')))
             ORDER BY CASE kind WHEN 'trunk' THEN 0 ELSE 1 END, {}, id DESC LIMIT 1",
            super::ci_runners::abandoned(state.ci.is_some())
        );
        let Some(row) = StoredEvaluation::find_by_statement(statement(
            sql,
            [
                self.project_id.as_str().into(),
                self.commit.as_str().into(),
                evaluation_key(&self.commit).into(),
            ],
        ))
        .one(&state.db)
        .await?
        else {
            return Ok(None);
        };
        if row.status == CheckStatus::Queued
            && let Some(why) = no_active_runner(state, &self.project_id).await?
        {
            return Ok(Some(FlakeEvaluation::empty(
                EvaluationStatus::Disabled,
                Some(why),
            )));
        }
        let system_runs = self.system_runs(state).await?;
        if let Some(refusal) = self.refusal(state, viewer, &self.commit).await? {
            return Ok(Some(FlakeEvaluation {
                system_runs,
                output_hidden: true,
                ..FlakeEvaluation::empty(row.status.into(), Some(refusal))
            }));
        }
        // The changes and the log also show the revision before.
        let before_refusal = match &row.before_commit {
            Some(before) => self.refusal(state, viewer, before).await?,
            None => None,
        };
        let invalid = |error| {
            ApiError::internal(format!(
                "could not read the saved flake evaluation: {error}"
            ))
        };
        let mut manifest: Manifest = row
            .manifest
            .as_deref()
            .map(decode_stored_manifest)
            .transpose()
            .map_err(invalid)?
            .unwrap_or_default();
        let mut changes = row
            .changes
            .as_deref()
            .filter(|_| before_refusal.is_none())
            .map(stored_changes)
            .transpose()
            .map_err(invalid)?;
        let project = state.registry.get(&self.path).await?;
        // An older commit may have built what this one changed or what it changed from, such as
        // when a push takes a change back.
        let modified: HashSet<built_closures::OutputKey> = changes
            .iter()
            .flatten()
            .filter(|change| change.kind == PACKAGES && change.change == Change::Modified)
            .filter_map(|change| Some((change.system.clone()?, change.name.clone())))
            .collect();
        let closures = async |commit: &str, evaluated: Option<built_closures::Derivations>| {
            let wanted = evaluated.map(|mut derivations| {
                derivations.retain(|key, _| modified.contains(key));
                derivations
            });
            built_closures::closures(&state.db, &project, commit, wanted.as_ref()).await
        };
        let evaluated = built_closures::derivations_of(&manifest.outputs);
        let new_snaps = closures(&self.commit, Some(evaluated)).await?;
        let derivations = manifest
            .outputs
            .iter()
            .filter_map(|o| o.derivation.as_deref());
        let cache_errors = project
            .storage
            .export_errors(project.id, &derivations.collect())
            .await?;
        {
            let builds = project
                .storage
                .read_all_builds(project.id, &self.commit)
                .await?;
            for output in &mut manifest.outputs {
                if output.kind != PACKAGES && output.kind != DEV_SHELLS {
                    continue;
                }
                output.cache_error = output
                    .derivation
                    .as_ref()
                    .and_then(|derivation| cache_errors.get(derivation).cloned());
                let Some(system) = output.system.as_deref() else {
                    continue;
                };
                if let Some(build) = builds
                    .iter()
                    .find(|b| b.kind == output.kind && b.attr == output.name && b.system == system)
                {
                    output.cached_store_path = Some(build.store_path.clone());
                    output.cached_nar_size = Some(build.nar_size);
                }
                let snap_key = if output.kind == DEV_SHELLS {
                    (system.to_owned(), format!("devShells.{}", output.name))
                } else {
                    (system.to_owned(), output.name.clone())
                };
                if let Some(built) = new_snaps.get(&snap_key)
                    && let Ok(snap) = ClosureSnapshot::parse(&built.json)
                {
                    let view = snap.to_view();
                    output.closure_size = Some(view.total_size);
                    output.closure_paths = Some(view.path_count);
                }
            }
        }
        if let (Some(before), Some(list)) = (row.before_commit.as_deref(), changes.as_mut())
            && !modified.is_empty()
        {
            let evaluated =
                built_closures::derivations(&state.db, self.project_id.as_str(), before).await?;
            let old_snaps = closures(before, evaluated).await?;
            for change in list.iter_mut() {
                if change.kind != PACKAGES || change.change != Change::Modified {
                    continue;
                }
                let Some(system) = change.system.as_deref() else {
                    continue;
                };
                let key = (system.to_owned(), change.name.clone());
                if let (Some(old), Some(new)) = (old_snaps.get(&key), new_snaps.get(&key))
                    && let (Ok(old_snap), Ok(new_snap)) = (
                        ClosureSnapshot::parse(&old.json),
                        ClosureSnapshot::parse(&new.json),
                    )
                {
                    change.closure_diff = Some(ClosureDiff::between(&old_snap, &new_snap));
                }
            }
        }
        let graph = row
            .build_graph
            .as_deref()
            .and_then(|json| BuildGraph::parse(json).ok());
        Ok(Some(FlakeEvaluation {
            status: row.status.into(),
            eval_status: manifest.eval_status,
            description: manifest.description,
            outputs: manifest.outputs,
            changes,
            log: before_refusal.or(row.log),
            graph,
            system_runs,
            output_hidden: false,
            can_run_checks: false,
            cache_failures: self.cache_failures(state).await?,
        }))
    }

    /// What the last job for the binary cache said on each system, if that added nothing and no other follows.
    async fn cache_failures(&self, state: &AppState) -> Result<Vec<CacheJobFailure>, DbErr> {
        let rows = state
            .db
            .query_all_raw(statement(
                "SELECT target_system, coalesce(log, '') FROM sandbox_jobs j
                 WHERE project_id = ?1 AND kind = 'cache' AND commit_id = ?2 AND cache_failures > 0
                   AND status NOT IN ('queued', 'running')
                 ORDER BY target_system",
                [self.project_id.as_str().into(), self.commit.as_str().into()],
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                let log: String = row.try_get_by_index(1)?;
                // The end of a log says most.
                let start = log.len().saturating_sub(MAX_EXPORT_ERROR_BYTES);
                Ok(CacheJobFailure {
                    system: row.try_get_by_index(0)?,
                    log: log[log.ceil_char_boundary(start)..].trim().to_owned(),
                })
            })
            .collect()
    }

    async fn system_runs(&self, state: &AppState) -> Result<Vec<SystemRunStatus>, DbErr> {
        #[derive(FromQueryResult)]
        struct SysRunRow {
            id: i64,
            target_system: String,
            status: CheckStatus,
            runner_name: Option<String>,
        }
        let sys_rows = SysRunRow::find_by_statement(statement(
            "SELECT j.id, j.target_system, j.status,
                    COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' AND j.attempt > 0 THEN 'local' ELSE NULL END) AS runner_name
             FROM sandbox_jobs j
             LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.project_id = ? AND j.commit_id = ? AND j.kind IN ('trunk', 'eval')
             ORDER BY j.kind DESC, j.id DESC",
            [self.project_id.as_str().into(), self.commit.as_str().into()],
        ))
        .all(&state.db)
        .await?;
        let mut seen_systems = HashSet::new();
        let mut system_runs = Vec::new();
        for r in sys_rows {
            if seen_systems.insert(r.target_system.clone()) {
                system_runs.push(SystemRunStatus {
                    job_id: r.id,
                    system: r.target_system,
                    status: r.status.into(),
                    runner_name: r.runner_name,
                });
            }
        }
        system_runs.sort_by(|a, b| a.system.cmp(&b.system));
        Ok(system_runs)
    }
}

/// The closures of the outputs of `commit`, also of those that an older commit built.
async fn closures_at(
    state: &AppState,
    project: &Project,
    commit: &str,
) -> ApiResult<built_closures::Closures> {
    let id = crate::server::proposals::rows::project_id(project);
    let evaluated = built_closures::derivations(&state.db, id.as_str(), commit).await?;
    built_closures::closures(&state.db, project, commit, evaluated.as_ref()).await
}

/// Closure diffs for every output whose closure at `from` and `to` is recorded, but for those that
/// both have from the same build.
pub async fn compare_closures(
    state: &AppState,
    viewer: &UserId,
    path: &ProjectPath,
    from: &str,
    to: &str,
) -> ApiResult<Vec<OutputClosureDiff>> {
    let snapshot = state.registry.snapshot(path).await?;
    let from_id = snapshot.resolve(from).await?;
    let to_id = snapshot.resolve(to).await?;
    let project = snapshot.project();
    let project_id = crate::server::proposals::rows::project_id(project);
    for commit in [&from_id, &to_id] {
        require_ci_output(state, Some(viewer), &project_id, &commit.hex()).await?;
    }
    let old_closures = closures_at(state, project, &from_id.hex()).await?;
    let new_closures = closures_at(state, project, &to_id.hex()).await?;
    let mut diffs = Vec::new();
    for (key, new) in new_closures {
        let Some(old) = old_closures.get(&key) else {
            continue;
        };
        if old.commit == new.commit {
            continue;
        }
        let (system, attr) = key;
        if let (Ok(old_snap), Ok(new_snap)) = (
            ClosureSnapshot::parse(&old.json),
            ClosureSnapshot::parse(&new.json),
        ) {
            diffs.push(OutputClosureDiff {
                attr,
                system,
                diff: ClosureDiff::between(&old_snap, &new_snap),
            });
        }
    }
    Ok(diffs)
}

/// Closure diff for a single `(system, attr)` package between two exact commits.
#[treat::rpc(browser)]
pub async fn closure_diff(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    from_commit: String,
    to_commit: String,
    attr: String,
    system: String,
) -> ApiResult<Option<ClosureDiff>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = crate::server::proposals::rows::project_id(&project);
    for commit in [&from_commit, &to_commit] {
        require_ci_output(state, Some(&viewer.user().id), &project_id, commit).await?;
    }
    let key = (system, attr);
    let old = closures_at(state, &project, &from_commit).await?;
    let new = closures_at(state, &project, &to_commit).await?;
    let (Some(old), Some(new)) = (old.get(&key), new.get(&key)) else {
        return Ok(None);
    };
    let (Ok(old_snap), Ok(new_snap)) = (
        ClosureSnapshot::parse(&old.json),
        ClosureSnapshot::parse(&new.json),
    ) else {
        return Ok(None);
    };
    Ok(Some(ClosureDiff::between(&old_snap, &new_snap)))
}

/// Full runtime closure breakdown for one cached package output at an exact commit.
#[treat::rpc(browser)]
pub async fn closure_snapshot(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
    attr: String,
    system: String,
) -> ApiResult<Option<ClosureSnapshotView>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = crate::server::proposals::rows::project_id(&project);
    require_ci_output(state, Some(&viewer.user().id), &project_id, &commit).await?;
    let Some(json) = project
        .storage
        .read_closure_snapshot(project.id, &commit, &system, &attr)
        .await?
    else {
        return Ok(None);
    };
    let Ok(mut snap) = ClosureSnapshot::parse(&json) else {
        return Ok(None);
    };
    if snap.closure.iter().all(|e| e.references.is_empty())
        && let Ok(narinfos) = project.storage.read_all_narinfos(project.id).await
    {
        let refs_by_hash: std::collections::HashMap<String, Vec<String>> = narinfos
            .into_iter()
            .map(|(hash, text)| {
                (
                    hash,
                    crate::server::nix_diff::parse_narinfo_references(&text),
                )
            })
            .collect();
        snap.hydrate_references(&refs_by_hash);
    }
    Ok(Some(snap.to_view()))
}

/// The evaluation cost of a proposal commit and of trunk, by the same guest image and for the same
/// system.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalCost {
    pub before: EvalStats,
    pub after: EvalStats,
}

/// What evaluating `head` and `base` cost, if finished jobs recorded both under equal conditions.
async fn eval_cost(
    db: &DatabaseConnection,
    project: &str,
    base: &str,
    head: &str,
) -> Result<Option<EvalCost>, DbErr> {
    let Some(row) = db
        .query_one_raw(statement(
            "SELECT b.eval_stats, h.eval_stats FROM sandbox_jobs h
             JOIN sandbox_jobs b ON b.project_id = h.project_id
                 AND b.image_id = h.image_id AND b.target_system = h.target_system
             WHERE h.project_id = ?1 AND h.commit_id = ?3 AND b.commit_id = ?2
                 AND h.eval_stats IS NOT NULL AND b.eval_stats IS NOT NULL
                 AND h.status IN ('passed', 'failed', 'timed_out')
                 AND b.status IN ('passed', 'failed', 'timed_out')
             ORDER BY h.target_system = ?4 DESC, h.id DESC, b.id DESC LIMIT 1",
            [
                project.into(),
                base.into(),
                head.into(),
                local_system().into(),
            ],
        ))
        .await?
    else {
        return Ok(None);
    };
    let stats = |index| -> Result<Option<EvalStats>, DbErr> {
        let json: String = row.try_get_by_index(index)?;
        Ok(serde_json::from_str(&json).ok())
    };
    Ok(stats(0)?
        .zip(stats(1)?)
        .map(|(before, after)| EvalCost { before, after }))
}

/// Combined Nix impact of a proposal commit against the commit of the project's default bookmark
/// (`trunk()`) that it branched off: lockfile changes, evaluated output changes, evaluation cost, and runtime closure deltas.
#[treat::schema]
pub struct ProposalNixImpact {
    pub base_commit: Option<String>,
    pub head_commit: String,
    pub has_nix: bool,
    pub lock_diffs: Vec<LockFileDiff>,
    pub output_changes: Option<Vec<FlakeChange>>,
    pub head_eval_errors: i64,
    /// Null unless both revisions were evaluated completely and under equal conditions.
    pub eval_cost: Option<EvalCost>,
    /// The CVEs that each changed package adds and removes, without those that the repository's
    /// whitelist accepts.
    pub cve_diffs: Vec<crate::server::ci_cve::OutputCveDiff>,
    /// Whether every changed output that users run was scanned and compared with trunk's. False
    /// without a vulnerability database or closure data, and if CI doesn't build one of them, such as
    /// a host: no CVE in `cve_diffs` then proves nothing about it, and `cve_note` names it.
    pub cve_scanned: bool,
    /// Whether that holds for every changed package that CI builds, and it built at least one if
    /// there are outputs that it doesn't build. Lock updates may merge by themselves on this.
    pub cve_built_scanned: bool,
    /// Why the CVEs weren't scanned completely, or what is wrong with the whitelist.
    pub cve_note: Option<String>,
    /// Semantic NixOS system diffs (systemd units, firewall ports, `/etc`, packages, kernel).
    pub nixos_diffs: Vec<NixosHostDiff>,
    /// Whether an evaluation of the commit is queued or running, so asking again will show more.
    pub evaluating: bool,
    /// Why the viewer sees only the lock file changes: what the evaluations of the two commits gave
    /// can show inputs that the viewer can't read.
    pub output_hidden: Option<String>,
}

/// The commit of trunk that the impact of `commit` is measured against: the one that it branched off,
/// so that what landed on trunk since doesn't show up reversed. If there are several, the tip.
async fn impact_base(snapshot: &Snapshot, commit: &CommitId) -> ApiResult<CommitId> {
    let trunk = snapshot.resolve("trunk()").await?;
    let range = vec![(trunk.clone(), commit.clone())];
    Ok(snapshot.combined_base(range).await?.unwrap_or(trunk))
}

/// Computes the Nix impact (lockfile diffs, evaluated output changes, and closure deltas) of
/// `commit` against the commit of `trunk()` that it branched off, without booting a VM.
#[treat::rpc(browser)]
pub async fn proposal_nix_impact(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<ProposalNixImpact> {
    proposal_nix_impact_inner(state, &viewer.user().id, &path, &commit).await
}

pub(crate) async fn proposal_nix_impact_inner(
    state: &AppState,
    user_id: &crate::server::typeid::UserId,
    path: &str,
    commit: &str,
) -> ApiResult<ProposalNixImpact> {
    let path = access::project_path(state, user_id, path).await?;
    let snapshot = state.registry.snapshot(&path).await?;
    let head_id = snapshot.resolve(commit).await?;
    let head_hex = head_id.hex();
    let base_id = impact_base(&snapshot, &head_id).await.ok();
    let base_hex = base_id.as_ref().map(|id| id.hex());

    let read = async |id: Option<&CommitId>, name: &str| match id {
        Some(id) => reads::flake_file(&snapshot, id, name)
            .await
            .unwrap_or_else(|err| FlakeFile::Unreadable(err.message)),
        None => FlakeFile::Missing,
    };
    let (head, base) = (Some(&head_id), base_id.as_ref());
    let head_flake = read(head, "flake.lock").await;
    let head_tack = read(head, ".tack/pins.lock.json").await;
    let head_tack_toml = read(head, ".tack/pins.toml").await;
    let base_flake = read(base, "flake.lock").await;
    let base_tack = read(base, ".tack/pins.lock.json").await;
    let has_nix = [
        &head_flake,
        &head_tack,
        &head_tack_toml,
        &base_flake,
        &base_tack,
    ]
    .iter()
    .any(|file| **file != FlakeFile::Missing)
        || has_evaluable_nix(&snapshot, &head_id)
            .await
            .unwrap_or(false);

    let origin = &state.auth_runtime.origin;
    let mut lock_diffs = Vec::new();
    if base_flake != head_flake {
        lock_diffs.extend(lock_diff::diff_flake_lock(&base_flake, &head_flake, origin));
    }
    if base_tack != head_tack {
        let toml = head_tack_toml.text();
        lock_diffs.extend(lock_diff::diff_tack_lock(
            &base_tack, &head_tack, toml, origin,
        ));
    }

    let project = snapshot.project();
    let project_id = crate::server::proposals::rows::project_id(project);
    let project_type_id = project_id.to_string();
    let mut output_hidden = None;
    for commit in std::iter::once(&head_hex).chain(&base_hex) {
        let audience = OutputAudience::of(state, &project_id, commit).await?;
        if let Some(refusal) = audience.refusal(&state.db, Some(user_id)).await? {
            output_hidden = Some(refusal);
            break;
        }
    }
    if output_hidden.is_some() {
        return Ok(ProposalNixImpact {
            base_commit: base_hex,
            head_commit: head_hex,
            has_nix,
            lock_diffs,
            output_changes: None,
            nixos_diffs: Vec::new(),
            head_eval_errors: 0,
            eval_cost: None,
            cve_diffs: Vec::new(),
            cve_scanned: false,
            cve_built_scanned: false,
            cve_note: None,
            evaluating: false,
            output_hidden,
        });
    }
    let load_manifest = async |commit_hex: &str| -> Option<Manifest> {
        let row = state
            .db
            .query_one_raw(statement(
                "SELECT manifest FROM sandbox_jobs
                 WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
                 AND manifest IS NOT NULL
                 ORDER BY CASE kind WHEN 'trunk' THEN 0 ELSE 1 END, id DESC LIMIT 1",
                [project_type_id.as_str().into(), commit_hex.into()],
            ))
            .await
            .ok()??;
        let json: String = row.try_get_by_index(0).ok()?;
        decode_stored_manifest(&json).ok()
    };

    let head_manifest = load_manifest(&head_hex).await;
    let head_eval_errors = head_manifest
        .as_ref()
        .map(|m| m.outputs.iter().filter(|o| o.error.is_some()).count() as i64)
        .unwrap_or(0);

    let base_manifest = match &base_hex {
        Some(base) => load_manifest(base).await,
        None => None,
    };
    let mut output_changes = match (&base_manifest, &head_manifest) {
        (Some(before), Some(after)) => Some(compare(before, after)),
        _ => None,
    };
    let nixos_diffs = match (&base_manifest, &head_manifest) {
        (Some(before), Some(after)) => compute_nixos_diffs(before, after),
        _ => Vec::new(),
    };

    if let (Some(changes), Some(before), Some(after)) =
        (output_changes.as_mut(), &base_manifest, &head_manifest)
        && changes.iter().any(|change| change.drv_diff.is_some())
    {
        let differences = Changes {
            files: match base_hex.as_deref() {
                Some(base) => crate::server::reads::compare(state, &path, base, &head_hex)
                    .await
                    .ok()
                    .filter(|diff| {
                        // Only a complete list says what else could be the cause.
                        !diff.truncated
                            && !diff.too_complex
                            && usize::try_from(diff.changed) == Ok(diff.files.len())
                    })
                    .map(|diff| diff.files.into_iter().map(|file| file.path).collect()),
                None => None,
            },
            inputs: lock_diffs
                .iter()
                .flat_map(|diff| &diff.entries)
                .map(|entry| {
                    ChangedInput::new(
                        &entry.name,
                        entry.old_nar_hash.as_deref(),
                        entry.new_nar_hash.as_deref(),
                    )
                })
                .collect(),
        };
        for change in changes {
            if let Some(diff) = &mut change.drv_diff {
                diff.explain(&before.graph, &after.graph, &differences);
            }
        }
    }

    let mut cves = ProposalCves::default();
    if let (Some(base), Some(changes)) = (base_hex.as_deref(), output_changes.as_mut()) {
        let old_closures = closures_at(state, project, base).await?;
        let new_closures = closures_at(state, project, &head_hex).await?;
        for change in changes.iter_mut() {
            if change.kind != PACKAGES || change.change != Change::Modified {
                continue;
            }
            let Some(system) = change.system.as_deref() else {
                continue;
            };
            let key = (system.to_owned(), change.name.clone());
            if let (Some(old), Some(new)) = (old_closures.get(&key), new_closures.get(&key))
                && let (Ok(old_snap), Ok(new_snap)) = (
                    ClosureSnapshot::parse(&old.json),
                    ClosureSnapshot::parse(&new.json),
                )
            {
                change.closure_diff = Some(ClosureDiff::between(&old_snap, &new_snap));
            }
        }
        let systems = super::ci_runners::eligible_systems(
            &state.db,
            &crate::server::proposals::rows::project_id(project),
            state.ci.is_some(),
        )
        .await?;
        cves = proposal_cves(
            state,
            &snapshot,
            &head_hex,
            changes,
            &systems,
            old_closures,
            new_closures,
        )
        .await?;
    } else if has_nix {
        cves.note = Some("trunk and this commit aren't both evaluated yet".to_owned());
    }

    let eval_cost = match &base_hex {
        Some(base) => eval_cost(&state.db, &project_type_id, base, &head_hex).await?,
        None => None,
    };
    // Without a runner, a queued job stays queued: do not make the page wait for it.
    let evaluating = head_manifest.is_none()
        && state
            .db
            .query_one_raw(statement(
                "SELECT 1 FROM sandbox_jobs
                 WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
                 AND status IN ('queued', 'running') LIMIT 1",
                [project_type_id.as_str().into(), head_hex.as_str().into()],
            ))
            .await?
            .is_some()
        && no_active_runner(state, &crate::server::proposals::rows::project_id(project))
            .await?
            .is_none();

    Ok(ProposalNixImpact {
        base_commit: base_hex,
        head_commit: head_hex,
        has_nix,
        lock_diffs,
        output_changes,
        nixos_diffs,
        head_eval_errors,
        eval_cost,
        cve_diffs: cves.diffs,
        cve_scanned: cves.scanned,
        cve_built_scanned: cves.built_scanned,
        cve_note: cves.note,
        evaluating,
        output_hidden: None,
    })
}

#[treat::schema]
pub struct FlakeHistoryOutput {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub ok: bool,
}

#[treat::schema]
pub struct FlakeHistoryClosure {
    pub attr: String,
    pub system: String,
    pub total_size: i64,
    pub path_count: i64,
}

#[treat::schema]
pub struct FlakeHistoryEntry {
    pub commit_id: String,
    pub status: EvaluationStatus,
    pub eval_status: EvalStatus,
    pub outputs: Vec<FlakeHistoryOutput>,
    pub closures: Vec<FlakeHistoryClosure>,
    /// The viewer may see only the status, as the outputs can show inputs that they can't read.
    pub output_hidden: bool,
}

/// Recent trunk evaluation & build history for a project (Hydra/Garnix-style matrix and closure
/// size trendline).
#[treat::rpc(browser)]
pub async fn flake_history(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<i64>,
) -> ApiResult<Vec<FlakeHistoryEntry>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = crate::server::proposals::rows::project_id(&project);
    let project_type_id = project_id.to_string();
    let limit = limit.unwrap_or(12).clamp(1, 20);

    #[derive(FromQueryResult)]
    struct HistoryRow {
        commit_id: String,
        status: CheckStatus,
        manifest: Option<String>,
        /// What CI built the commit for, also if its runner is gone by now.
        systems: String,
    }

    let rows = HistoryRow::find_by_statement(statement(
        "SELECT commit_id, status, manifest,
                (SELECT json_group_array(DISTINCT coalesce(built.target_system, ?1))
                 FROM sandbox_jobs built
                 WHERE built.project_id = job.project_id AND built.kind = 'trunk'
                     AND built.commit_id = job.commit_id) AS systems
         FROM sandbox_jobs job
         WHERE project_id = ?2 AND kind = 'trunk' AND status NOT IN ('queued', 'running')
         ORDER BY id DESC LIMIT ?3",
        [
            local_system().into(),
            project_type_id.as_str().into(),
            (limit * 2).into(),
        ],
    ))
    .all(&state.db)
    .await?;

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        if entries.len() >= usize::try_from(limit).unwrap_or(12) {
            break;
        }
        if !seen.insert(row.commit_id.clone()) {
            continue;
        }
        let audience = OutputAudience::of(state, &project_id, &row.commit_id).await?;
        let refusal = audience.refusal(&state.db, Some(&viewer.user().id)).await?;
        if refusal.is_some() {
            entries.push(FlakeHistoryEntry {
                commit_id: row.commit_id,
                status: row.status.into(),
                eval_status: EvalStatus::Complete,
                outputs: Vec::new(),
                closures: Vec::new(),
                output_hidden: true,
            });
            continue;
        }
        let manifest = row
            .manifest
            .as_deref()
            .and_then(|json| decode_stored_manifest(json).ok())
            .unwrap_or_default();
        let systems: Vec<String> =
            serde_json::from_str(&row.systems).map_err(ApiError::internal)?;
        let outputs = manifest
            .outputs
            .into_iter()
            .filter(|o| {
                o.system
                    .as_ref()
                    .is_none_or(|system| systems.contains(system))
            })
            .map(|o| FlakeHistoryOutput {
                kind: o.kind,
                system: o.system,
                name: o.name,
                ok: o.error.is_none(),
            })
            .collect();
        let snaps = project
            .storage
            .read_closure_snapshots(project.id, &row.commit_id)
            .await
            .unwrap_or_default();
        let mut closures: Vec<FlakeHistoryClosure> = snaps
            .into_iter()
            .filter_map(|((system, attr), json)| {
                let snap = ClosureSnapshot::parse(&json).ok()?;
                let view = snap.to_view();
                Some(FlakeHistoryClosure {
                    attr,
                    system,
                    total_size: view.total_size,
                    path_count: view.path_count,
                })
            })
            .collect();
        closures.sort_by(|a, b| a.attr.cmp(&b.attr).then_with(|| a.system.cmp(&b.system)));
        entries.push(FlakeHistoryEntry {
            commit_id: row.commit_id,
            status: row.status.into(),
            eval_status: manifest.eval_status,
            outputs,
            closures,
            output_hidden: false,
        });
    }
    Ok(entries)
}

#[treat::schema]
pub struct BinaryCacheGcStatus {
    pub reclaimable_nars: i64,
    pub protected_nars: i64,
    pub protected_commits: i64,
    /// The builds that these numbers keep. A cleanup takes this and `reclaimable_nars`.
    pub keep_trunk_builds: i64,
    pub can_maintain: bool,
}

#[treat::schema]
pub struct BinaryCacheGcResult {
    pub removed_nars: i64,
    pub kept_nars: i64,
}

/// Plans a cleanup of the project's binary cache, and gives how many commits it keeps the builds of.
///
/// It keeps, with all outputs and the runtime closure of each, the packages of published releases,
/// those of the latest `keep` commits that trunk jobs built something of, and those that trunk has
/// now. CI builds only what a push changed, so the last ones can be older than any `keep`.
///
/// It fails while a job of trunk runs: that job publishes its NARs one by one, and names what they are
/// only once all are there.
async fn plan_cleanup(
    tx: &mut SqliteConnection,
    project: &Project,
    keep: i64,
) -> ApiResult<(CacheCleanup, usize)> {
    let id = crate::server::proposals::rows::project_id(project);
    let id = id.as_str();
    let publishing: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sandbox_jobs
                        WHERE project_id = ? AND kind IN ('trunk', 'cache') AND status = 'running')",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if publishing {
        return Err(ApiError::conflict(
            "cache_busy",
            "A job of trunk is running and may be publishing packages. Try again once it has ended.",
        ));
    }
    let mut commits: HashSet<String> = sqlx::query_scalar(
        "SELECT commit_id FROM releases WHERE project_id = ? AND commit_id IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    commits.extend(Storage::recent_build_commits(tx, project.id, keep).await?);
    let paths: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(artifact.value, '$.store_path')
         FROM releases, json_each(releases.artifacts) artifact WHERE project_id = ?",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;

    // What trunk has now is what its newest evaluation for each system says. If that failed, the
    // one before still protects the packages it found.
    const NEWEST: &str = "SELECT MAX(id) FROM sandbox_jobs
        WHERE project_id = ?1 AND kind = 'trunk' AND manifest IS NOT NULL GROUP BY target_system";
    let outputs: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT output.value ->> '$.kind', job.target_system, output.value ->> '$.name'
         FROM sandbox_jobs job, json_each(job.manifest, '$.outputs') output
         WHERE job.id IN ({NEWEST}) AND output.value ->> '$.system' = job.target_system"
    )))
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let kept_commits = serde_json::to_string(&commits).map_err(ApiError::internal)?;
    // The jobs first: a project keeps the manifest of every commit, and reading one takes a while.
    let derivations: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH newest (id) AS MATERIALIZED ({NEWEST}),
              kept (id, whole) AS MATERIALIZED (
                  SELECT id, 0 FROM newest
                  UNION ALL
                  SELECT job.id, 1 FROM json_each(?2) wanted CROSS JOIN sandbox_jobs job
                  WHERE job.project_id = ?1 AND job.commit_id = wanted.value
                      AND job.kind IN ('trunk', 'eval') AND job.manifest IS NOT NULL)
         SELECT DISTINCT output.value ->> '$.derivation'
         FROM kept CROSS JOIN sandbox_jobs job ON job.id = kept.id
             CROSS JOIN json_each(job.manifest, '$.outputs') output
         WHERE (kept.whole OR output.value ->> '$.system' = job.target_system)
             AND output.value ->> '$.derivation' IS NOT NULL"
    )))
    .bind(id)
    .bind(kept_commits)
    .fetch_all(&mut *tx)
    .await?;

    let kept = commits.len();
    let roots = CacheRoots {
        commits,
        derivations: derivations.into_iter().collect(),
        outputs: outputs.into_iter().collect(),
        paths: paths.into_iter().flatten().collect(),
    };
    let cleanup = Storage::plan_cache_cleanup(tx, project.id, &roots).await?;
    if !cleanup.remove.is_empty() {
        let evaluated: bool =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT EXISTS ({NEWEST})")))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if !evaluated {
            return Err(ApiError::conflict(
                "trunk_not_evaluated",
                "CI has not evaluated trunk yet, so it is unknown which packages trunk still has.",
            ));
        }
    }
    Ok((cleanup, kept))
}

/// The builds that a cleanup keeps for the number that someone asked for.
fn kept_builds(asked: i64) -> i64 {
    asked.clamp(1, 100)
}

/// What a cleanup of the project's binary cache that keeps the latest `keep_trunk_builds` trunk
/// builds would remove ([`plan_cleanup`]).
#[treat::rpc(browser)]
pub async fn binary_cache_gc_preview(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: i64,
) -> ApiResult<BinaryCacheGcStatus> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = crate::server::proposals::rows::project_id(&project);
    let can_maintain =
        crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await?;
    let keep = kept_builds(keep_trunk_builds);
    let mut tx = project.storage.read_tx().await?;
    let (cleanup, commits) = plan_cleanup(&mut tx, &project, keep).await?;
    Ok(BinaryCacheGcStatus {
        reclaimable_nars: saturating_i64(cleanup.remove.len()),
        protected_nars: saturating_i64(cleanup.kept),
        protected_commits: saturating_i64(commits),
        keep_trunk_builds: keep,
        can_maintain,
    })
}

/// Cleans the project's binary cache, for its maintainers. It removes at most the
/// `reclaimable_nars` that the preview for the same `keep_trunk_builds` told them, and fails if
/// there is more to remove by now.
#[treat::rpc(browser)]
pub async fn run_binary_cache_gc(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: i64,
    reclaimable_nars: i64,
) -> ApiResult<BinaryCacheGcResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = crate::server::proposals::rows::project_id(&project);
    if !crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run binary cache garbage collection.",
        ));
    }
    clean_binary_cache(&project, keep_trunk_builds, reclaimable_nars).await
}

pub(crate) async fn clean_binary_cache(
    project: &Project,
    keep_trunk_builds: i64,
    reclaimable_nars: i64,
) -> ApiResult<BinaryCacheGcResult> {
    let storage = &project.storage;
    // Planned and done in one write transaction: no job starts to publish, and no release pins a
    // package, in between.
    let mut tx = storage.write_tx().await?;
    let (cleanup, _) = plan_cleanup(&mut tx, project, kept_builds(keep_trunk_builds)).await?;
    let removed_nars = saturating_i64(cleanup.remove.len());
    if removed_nars > reclaimable_nars {
        return Err(ApiError::conflict(
            "cache_changed",
            format!(
                "The cache changed: this would remove {removed_nars} NARs now, not \
                 {reclaimable_nars}. Look at the new number and try again."
            ),
        ));
    }
    storage.clean_cache(&mut tx, project.id, &cleanup).await?;
    tx.commit().await?;
    Ok(BinaryCacheGcResult {
        removed_nars,
        kept_nars: saturating_i64(cleanup.kept),
    })
}

/// The exact revision's recorded evaluation, if there is one.
#[treat::rpc(browser)]
pub async fn flake_evaluation(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<Option<FlakeEvaluation>> {
    let evaluation = flake_evaluation_inner(state, &viewer.user().id, &path, &commit).await?;
    let Some(mut evaluation) = evaluation else {
        return Ok(None);
    };
    evaluation.can_run_checks =
        can_run_trunk_checks(state, viewer.user(), &path, &commit, &evaluation).await?;
    Ok(Some(evaluation))
}

/// The trunk jobs of a commit.
struct TrunkRuns {
    /// The systems with a runner for the project on which no job of the commit waits or runs. A job
    /// that waits for the runner of another system doesn't hold these up.
    startable: Vec<String>,
    /// Whether any system has a runner.
    has_runner: bool,
    /// The last push of the commit and what trunk was before, if that queued a job.
    push: Option<(i64, Option<String>)>,
}

impl TrunkRuns {
    async fn of(
        db: &impl ConnectionTrait,
        project: &ProjectId,
        commit: &str,
        local: bool,
    ) -> Result<Self, DbErr> {
        #[derive(FromQueryResult)]
        struct Run {
            seq: i64,
            before_commit: Option<String>,
            target_system: String,
            pending: bool,
        }
        let mut systems = super::ci_runners::eligible_systems_conn(db, project, local).await?;
        let has_runner = !systems.is_empty();
        let runs = Run::find_by_statement(statement(
            "SELECT CAST(job_key AS INTEGER) AS seq, before_commit, target_system,
                    status IN ('queued', 'running') AS pending
             FROM sandbox_jobs WHERE project_id = ? AND kind = 'trunk' AND commit_id = ?
             ORDER BY seq DESC",
            [project.as_str().into(), commit.into()],
        ))
        .all(db)
        .await?;
        systems.retain(|system| {
            !runs
                .iter()
                .any(|run| run.pending && run.target_system == *system)
        });
        Ok(Self {
            startable: systems,
            has_runner,
            push: runs
                .into_iter()
                .next()
                .map(|run| (run.seq, run.before_commit)),
        })
    }
}

/// Why no evaluation of `project` starts now, if none does: nothing takes its jobs, or only a paused or
/// stopped runner.
async fn no_active_runner(state: &AppState, project: &ProjectId) -> Result<Option<String>, DbErr> {
    let local = state.ci.is_some();
    let ready = super::ci_runners::eligible_systems(&state.db, project, local).await?;
    if !ready.is_empty() {
        return Ok(None);
    }
    let why = super::ci_runners::missing_runner(&state.db, project, local).await?;
    Ok(Some(why.unwrap_or_else(|| {
        "Sandbox CI is not enabled on this server.".to_owned()
    })))
}

/// Whether `user` may start the checks of `commit` with [`run_trunk_checks`], which was evaluated to
/// `evaluation`.
async fn can_run_trunk_checks(
    state: &AppState,
    user: &user::Model,
    path: &str,
    commit: &str,
    evaluation: &FlakeEvaluation,
) -> ApiResult<bool> {
    if evaluation.output_hidden {
        return Ok(false);
    }
    let path = project_path(path)?;
    let project = state.registry.get(&path).await?;
    let project_id = crate::server::proposals::rows::project_id(&project);
    if is_wiki(path.as_str())
        || !crate::server::projects::can_maintain(&state.db, &project_id, user).await?
        || TrunkRuns::of(&state.db, &project_id, commit, state.ci.is_some())
            .await?
            .startable
            .is_empty()
    {
        return Ok(false);
    }
    let snapshot = state.registry.snapshot(&path).await?;
    Ok(snapshot
        .resolve("trunk()")
        .await
        .is_ok_and(|trunk| trunk.hex() == commit))
}

/// Runs the trunk job of `commit` again, for a maintainer, on every system that has a runner
/// and no such job already. `commit` has to be the tip of trunk still.
///
/// The job also adds the packages to the binary cache that it lacks, and tries those again that earlier
/// jobs failed to add. It is the job of the same push: effects that ran don't run again, and those that
/// waited for it, as it had failed, run once it passes.
#[treat::rpc(browser)]
pub async fn run_trunk_checks(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<()> {
    let user = viewer.user();
    let path = access::project_path(state, &user.id, &path).await?;
    if is_wiki(path.as_str()) {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "A wiki has no sandbox checks",
        ));
    }
    let project = state.registry.get(&path).await?;
    let project_id = crate::server::proposals::rows::project_id(&project);
    if !crate::server::projects::can_maintain(&state.db, &project_id, user).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run checks",
        ));
    }
    let snapshot = state.registry.snapshot(&path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    if trunk.hex() != commit {
        return Err(ApiError::conflict(
            "stale_state",
            "Trunk moved. Open its page and try again.",
        ));
    }
    require_ci_output(state, Some(&user.id), &project_id, &commit).await?;
    let latest = project.storage.latest_seq(project.id).await?;
    let local = state.ci.is_some();
    project.storage.retry_exports(project.id).await?;
    // Two at once must not both find that nothing runs.
    let txn = state.db.begin_with_options(immediate()).await?;
    let runs = TrunkRuns::of(&txn, &project_id, &commit, local).await?;
    if !runs.has_runner {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "No active runner takes jobs of this project",
        ));
    }
    if runs.startable.is_empty() {
        return Err(ApiError::conflict(
            "ci_busy",
            "The checks of trunk are queued or running already",
        ));
    }
    // Without a job, trunk moved here before the project had a runner.
    let (seq, before) = runs
        .push
        .unwrap_or_else(|| (saturating_i64(latest.unwrap_or(0)), None));
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'queued', runner_id = NULL, lease_token_hash = NULL, lease_expires_at = NULL,
             finished_at = NULL, earlier_attempts = attempt
         WHERE project_id = ?1 AND kind = 'trunk' AND commit_id = ?2
           AND CAST(job_key AS INTEGER) = ?3
           AND target_system IN (SELECT value FROM json_each(?4))",
        [
            project_id.as_str().into(),
            commit.as_str().into(),
            seq.into(),
            serde_json::to_string(&runs.startable)
                .map_err(ApiError::internal)?
                .into(),
        ],
    ))
    .await?;
    // The systems that had no runner at the time of the push.
    let push = u64::try_from(seq).map_err(ApiError::internal)?;
    queue_trunk(&txn, &project_id, push, before.as_deref(), &commit, local).await?;
    txn.commit().await?;
    state.runner_hub.notify_jobs();
    tracing::info!(project = %path, commit, user = %user.id, "started the checks of trunk again");
    Ok(())
}

pub(crate) async fn flake_evaluation_inner(
    state: &AppState,
    user_id: &crate::server::typeid::UserId,
    path: &str,
    commit: &str,
) -> ApiResult<Option<FlakeEvaluation>> {
    access::project_path(state, user_id, path).await?;
    Revision::resolve(state, path, commit.to_owned())
        .await?
        .recorded(state, user_id)
        .await
}

/// The exact revision's evaluation, queued on the first visit. It never queues a build, and
/// nothing for a wiki.
#[treat::rpc(browser)]
pub async fn evaluate_flake(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<FlakeEvaluation> {
    let user = viewer.user();
    let viewer = &user.id;
    access::project_path(state, viewer, &path).await?;
    let revision = Revision::resolve(state, &path, commit).await?;
    if let Some(mut evaluation) = revision.recorded(state, viewer).await? {
        evaluation.can_run_checks =
            can_run_trunk_checks(state, user, &path, &revision.commit, &evaluation).await?;
        return Ok(evaluation);
    }
    if is_wiki(revision.path.as_str()) {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some("The flake of a wiki is not evaluated.".into()),
        ));
    }
    let project_id = revision.project_id.clone();
    if let Some(why) = no_active_runner(state, &project_id).await? {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Disabled,
            Some(why),
        ));
    }
    let snapshot = state.registry.snapshot(&revision.path).await?;
    if !has_evaluable_nix(&snapshot, &revision.id).await? {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some(
                "This revision has no regular flake.nix or Tack entrypoint (.tack/pins.toml with ci.nix or default.nix)."
                    .into(),
            ),
        ));
    }
    if let Some(refusal) = revision.refusal(state, viewer, &revision.commit).await? {
        return Ok(FlakeEvaluation {
            output_hidden: true,
            ..FlakeEvaluation::empty(EvaluationStatus::Error, Some(refusal))
        });
    }
    let queued = queue_evaluation(
        &state.db,
        &project_id,
        &revision.commit,
        None,
        state.ci.is_some(),
    )
    .await?;
    if queued {
        state.runner_hub.notify_jobs();
    }
    if !queued && revision.recorded(state, viewer).await?.is_none() {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some("The evaluation queue is full. Reload this page to try again.".into()),
        ));
    }
    Ok(FlakeEvaluation::empty(EvaluationStatus::Queued, None))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, sea_orm::EnumIter, sea_orm::DeriveActiveEnum)]
#[sea_orm(
    rs_type = "String",
    db_type = "String(StringLen::None)",
    rename_all = "snake_case"
)]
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
    /// The effect of an effect job, or the output kind that a reproducibility job rebuilds.
    pub(super) effect_name: Option<String>,
    /// Counts all runs of the job, so that what one of them left is never taken for another's.
    pub(super) attempt: i64,
    /// The value of `attempt` when a maintainer last started the job again.
    pub(super) earlier_attempts: i64,
}

/// The columns of a [`Job`].
pub(super) const JOB_ROW: &str = "id, project_id, kind, commit_id, before_commit, proposal_id,
    proposal_number, target_system, bookmark, effect_name, attempt,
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
    state.background.every(CACHE_SCAN_INTERVAL, {
        let state = state.clone();
        move || {
            let state = state.clone();
            async move {
                if let Err(error) = queue_missing_cache_jobs(&state).await {
                    tracing::warn!("could not look for packages that binary caches lack: {error}");
                }
            }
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
async fn claim_next(db: &DatabaseConnection) -> Result<Option<Job>, DbErr> {
    let sql = format!(
        "UPDATE sandbox_jobs SET status = 'running', attempt = attempt + 1, log = NULL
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
    let waiting = statement(waiting, [local_system().into()]);
    if state.db.query_one_raw(waiting).await?.is_none() {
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
    let stored = store_outcome(state, &job, None, outcome, image).await;
    ci::collect_caches(state, runner).await;
    if stored {
        finished(state, &job).await;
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
            if let Ok(None) = db.query_one_raw(statement(running, [id.into()])).await {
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

/// Tries to store the end of a job until the database takes it: one that stays `running` holds up others,
/// and nothing else would end it.
pub(super) struct EndStore {
    job: i64,
    tries: u32,
    pause: Duration,
}

impl EndStore {
    pub(super) fn new(job: i64) -> Self {
        Self {
            job,
            tries: 0,
            pause: STORE_PAUSE,
        }
    }

    /// Notes that the database refused the end with `error`. Gives whether it did so [`STORE_TRIES`] times:
    /// then the job may end as an error instead.
    pub(super) fn refused(&mut self, error: &DbErr) -> bool {
        self.tries += 1;
        tracing::error!(
            job = self.job,
            tries = self.tries,
            "could not store the end of a CI job: {error}"
        );
        self.tries >= STORE_TRIES
    }

    /// Waits before the next try.
    pub(super) async fn wait(&mut self) {
        tokio::time::sleep(self.pause).await;
        self.pause = (self.pause * 2).min(MAX_STORE_PAUSE);
    }
}

/// Ends `job` with `outcome`, if it still runs under `lease`, the hash of a remote runner's lease token.
/// Gives whether it did. Waits for a database that doesn't take it, see [`EndStore`].
pub(super) async fn store_outcome(
    state: &AppState,
    job: &Job,
    lease: Option<&str>,
    mut outcome: Outcome,
    image: Option<String>,
) -> bool {
    ci::limit_log(&mut outcome.log);
    let mut store = EndStore::new(job.id);
    loop {
        let whole = try_store_outcome(state, job, lease, outcome.clone(), image.clone());
        let error = match whole.await {
            Ok(stored) => return stored,
            Err(error) => error,
        };
        if store.refused(&error) {
            let lost = Outcome {
                result: outcome.result.clone(),
                elapsed_ms: outcome.elapsed_ms,
                uses: outcome.uses.clone(),
                ..Outcome::without_manifest(
                    CheckStatus::Error,
                    format!("The database did not take the result of this job: {error}"),
                )
            };
            if let Ok(stored) = try_store_outcome(state, job, lease, lost, None).await {
                return stored;
            }
        }
        store.wait().await;
    }
}

async fn try_store_outcome(
    state: &AppState,
    job: &Job,
    lease: Option<&str>,
    outcome: Outcome,
    image: Option<String>,
) -> Result<bool, DbErr> {
    let passed = outcome.status == CheckStatus::Passed;
    // Whoever sees that a proposal's checks are over finds their output too.
    let txn = state.db.begin_with_options(immediate()).await?;
    let stored = txn
        .execute_raw(statement(
            "UPDATE sandbox_jobs
             SET status = ?, manifest = ?, changes = ?, log = ?, image_id = ?, build_graph = ?,
                 eval_stats = ?, result_json = COALESCE(?, result_json), finished_at = ?,
                 lease_expires_at = NULL,
                 cache_failures = CASE WHEN kind <> 'cache' OR ? THEN 0 ELSE cache_failures + 1 END
             WHERE id = ? AND status = 'running' AND lease_token_hash IS ?",
            [
                sea_orm::ActiveEnum::to_value(&outcome.status).into(),
                outcome.manifest.into(),
                outcome.changes.into(),
                outcome.log.into(),
                image.into(),
                outcome.build_graph.into(),
                outcome.eval_stats.into(),
                outcome.result.into(),
                now_millis().into(),
                outcome.progress.into(),
                job.id.into(),
                lease.into(),
            ],
        ))
        .await?;
    let stored = stored.rows_affected() > 0;
    if stored && job.kind == JobKind::Proposal {
        ci::show_checks(&txn, job, passed, outcome.report, outcome.elapsed_ms).await?;
    }
    if stored {
        secrets::record_uses(&txn, Some(job.id), &job.project_id, &outcome.uses).await?;
    }
    txn.commit().await?;
    Ok(stored)
}

/// Tells who waits for `job` that it has ended, on whichever runner.
pub(super) async fn finished(state: &AppState, job: &Job) {
    let of_proposal = job.kind == JobKind::Proposal
        || (job.kind == JobKind::Eval && job.proposal_number.is_some());
    if of_proposal {
        crate::server::lock_update::on_proposal_checks_finished(
            state,
            &job.project_id,
            job.proposal_id.as_deref(),
            &job.commit_id,
        )
        .await;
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
    /// What the job used of the project's secrets, for the audit log.
    pub(super) uses: Vec<SecretUse>,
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
            uses: Vec::new(),
        }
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

async fn execute(state: &AppState, runner: &Arc<Runner>, job: &Job) -> anyhow::Result<Outcome> {
    match job.kind {
        JobKind::Trunk | JobKind::Deploy | JobKind::Eval => run_flake(state, runner, job).await,
        JobKind::Proposal => ci::run(state, runner, job).await,
        JobKind::Scratch => super::ci_scratch::run(state, runner, job).await,
        JobKind::Reproducibility => run_reproducibility(state, runner, job).await,
        JobKind::Cache => run_cache_job(state, runner, job).await,
        JobKind::Effect => anyhow::bail!("Effects have a queue of their own"),
    }
}

/// The NARs of a rebuild that one output may have.
pub(super) const MAX_REBUILD_NAR: u64 = RunnerFileKind::ReproNar.max_bytes();

/// Builds `packages` and runs the checks for `job`: the status, the log, and the build graph. Keeps a
/// failed build for debug sessions.
async fn check_job(
    state: &AppState,
    job: &Job,
    vm: &PreparedGuest,
    packages: &[&str],
) -> (CheckStatus, String, Option<String>) {
    let (status, log, _, graph) = guest::check_with_options(vm, packages, true, None).await;
    if matches!(status, CheckStatus::Failed | CheckStatus::TimedOut) {
        super::ci_debug::capture_failure_snapshot(
            state,
            job.id,
            &job.project_id,
            &job.commit_id,
            &job.target_system,
            vm,
            graph.as_deref(),
        )
        .await;
    }
    (status, log, graph)
}

async fn run_reproducibility(
    state: &AppState,
    runner: &Runner,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome::without_manifest(
            CheckStatus::Passed,
            ci::NO_FLAKE.into(),
        ));
    }
    let vm = guest::start(
        state,
        runner,
        &checkout,
        Some(job.id),
        job.bookmark.as_deref(),
        CacheAccess::Read,
    )
    .await?;
    let result = rebuild_outputs(state, runner, &vm, &checkout.project, job).await;
    vm.close().await;
    result
}

/// Rebuilds the outputs that `job` names, one derivation at a time, and records each result at once.
/// Stops early when more urgent jobs wait, as this one has the only slot.
async fn rebuild_outputs(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    project: &Project,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let (manifest, mut log) = match evaluate(vm).await {
        Ok(evaluated) => evaluated,
        Err((status, error)) => return Ok(Outcome::without_manifest(status, error)),
    };
    let plan = plan_builds(state, project, job, &manifest, None, false).await?;
    log.push_str(&plan.note);
    let limits = JobLimits::default();
    let started = Instant::now();
    let mut nar_bytes = limits.rebuild_nar_bytes;
    let mut results = Vec::new();
    for (index, derivation) in plan.packages.iter().enumerate() {
        let left = plan.packages.len() - index;
        if started.elapsed() >= Duration::from_secs(limits.rebuild_total_secs) {
            let _ = writeln!(
                log,
                "The time is up; {left} derivation(s) are left for the next run."
            );
            break;
        }
        if index > 0 && must_make_room(state, runner, job).await {
            let _ = writeln!(
                log,
                "Other jobs wait; {left} derivation(s) are left for the next run."
            );
            break;
        }
        let nars = tempfile::Builder::new()
            .prefix("rebuild-")
            .tempdir_in(runner.machine.scratch())?;
        let limit = Duration::from_secs(limits.rebuild_secs);
        let max = nar_bytes.min(MAX_REBUILD_NAR);
        let (outcome, kept) = guest::rebuild(vm, derivation, limit, max, nars.path()).await?;
        nar_bytes = nar_bytes.saturating_sub(kept);
        results.push(record_rebuild(state, job, &manifest, &outcome, Some(nars.path())).await?);
        log.push_str(&results.last().expect("one was added").1);
    }
    let status = rebuild_status(results.iter().map(|(status, _)| *status), &mut log);
    Ok(Outcome::without_manifest(status, log))
}

/// The result of a reproducibility job whose rebuilds ended as `results`.
pub(super) fn rebuild_status(
    results: impl Iterator<Item = ReproStatus>,
    log: &mut String,
) -> CheckStatus {
    let results: Vec<_> = results.collect();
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
    nars: Option<&Path>,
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
        let waiting = state
            .db
            .query_one_raw(statement(sql, [local_system().into()]));
        Ok::<_, DbErr>(waiting.await?.is_some())
    };
    waits.await.unwrap_or_else(|error| {
        // What the job did so far must not be lost with it.
        tracing::warn!(job = job.id, "could not look for waiting jobs: {error}");
        true
    })
}

/// Whether evaluating an output of `system`, or of all systems, failed. That fails a job, except for a
/// code index, which is an extra.
pub(super) fn has_eval_error(manifest: &Manifest, system: &str) -> bool {
    manifest.outputs.iter().any(|output| {
        output.error.is_some()
            && output.kind != SCIP
            && output.system.as_deref().is_none_or(|own| own == system)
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
            }
        }
        JobKind::Proposal => {
            let (id, commit) = (&job.project_id, &job.commit_id);
            return Ok(plan_proposal(state, project, id, commit, manifest, system).await);
        }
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

/// The derivations of the effects of `manifest` for `system`.
fn effects_of<'a>(manifest: &'a Manifest, system: &'a str) -> impl Iterator<Item = &'a str> {
    manifest
        .outputs
        .iter()
        .filter(move |output| {
            output.kind == EFFECTS && output.system.as_deref().is_none_or(|own| own == system)
        })
        .filter_map(|output| output.derivation.as_deref())
}

/// What the build of a bookmark left besides its log.
#[derive(Default)]
pub(super) struct TrunkArtifacts {
    /// The store paths in the project's binary cache.
    pub(super) published: Vec<Published>,
    /// The exported closure of each effect, by its derivation. The files are moved.
    pub(super) effects: Vec<(String, PathBuf)>,
    pub(super) scip: Vec<ScipResult>,
}

/// What follows a trunk or deploy build that ended as `status`, on whichever runner: records the
/// outputs, stages the closures of effects, stores the code index, and queues the effects. Gives the
/// job's status, and adds to its `log`.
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
        let commit = &job.commit_id;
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
    for (derivation, closure) in &artifacts.effects {
        super::ci_effects::stage_effect_closure(
            state,
            &job.project_id,
            &job.commit_id,
            derivation,
            closure,
        )
        .await
        .with_context(|| format!("Could not keep the closure of the effect {derivation}"))?;
    }
    let bookmark = match &job.bookmark {
        Some(bookmark) => bookmark.clone(),
        None => default_bookmark(&state.db, &job.project_id).await?,
    };
    // An effect may start before this job has ended, and finds its derivation here.
    state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET manifest = ? WHERE id = ?",
            [serde_json::to_string(manifest)?.into(), job.id.into()],
        ))
        .await?;
    super::ci_effects::enqueue_effects_for_push(
        state,
        &job.project_id,
        &bookmark,
        &job.commit_id,
        job.id,
        &manifest.outputs,
    )
    .await
    .context("Could not queue the effects")?;
    if job.kind == JobKind::Trunk {
        state
            .db
            .execute_raw(statement(
                "UPDATE ci_projects SET cache_held = 0 WHERE project_id = ? AND cache_held = 1",
                [job.project_id.as_str().into()],
            ))
            .await?;
    }
    Ok(CheckStatus::Passed)
}

async fn default_bookmark(db: &DatabaseConnection, project: &ProjectId) -> anyhow::Result<String> {
    let row = db.query_one_raw(statement(
        "SELECT default_bookmark FROM projects WHERE id = ?",
        [project.as_str().into()],
    ));
    let row = row.await?.context("The project no longer exists")?;
    Ok(row.try_get_by_index(0)?)
}

async fn run_flake(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let builds = job.builds_bookmark();
    let (before, mut log) = match job.before_commit.as_deref() {
        Some(commit) => match previous_manifest(state, runner, job, commit).await {
            Ok(manifest) => (Some(manifest), String::new()),
            Err(error) => (
                None,
                format!(
                    "Could not evaluate the previous revision. Building all local packages.\n{error:#}\n"
                ),
            ),
        },
        None => (None, String::new()),
    };
    let empty = Manifest::default();
    let baseline = if builds && job.before_commit.is_none() {
        Some(&empty)
    } else {
        before.as_ref()
    };
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    if !checkout.has_nix_entrypoint()? {
        let changes = baseline.map(|old| compare(old, &empty));
        let mut log = ci::NO_FLAKE.to_owned();
        let mut status = CheckStatus::Passed;
        if builds {
            // The effects that an earlier commit scheduled end here.
            let nothing = TrunkArtifacts::default();
            let project = &checkout.project;
            status =
                finish_trunk_job(state, project, job, &empty, status, nothing, &mut log).await?;
        }
        let outcome = Outcome::without_manifest(status, log);
        return Ok(outcome.with_manifest(&empty, changes.as_deref())?);
    }
    // A deploy bookmark is as trusted as trunk, but its builds are not what others get.
    let access = if job.kind == JobKind::Trunk {
        CacheAccess::ReadWrite
    } else {
        CacheAccess::Read
    };
    let vm = guest::start(
        state,
        runner,
        &checkout,
        Some(job.id),
        job.bookmark.as_deref(),
        access,
    )
    .await?;
    let result = async {
        let manifest = match evaluate(&vm).await {
            Ok((manifest, diagnostic)) => {
                log.push_str(&diagnostic);
                manifest
            }
            Err((status, error)) => {
                log.push_str(&error);
                let mut outcome = Outcome::without_manifest(status, log);
                // Checks still run if manifest evaluation fails for one output. Never guess a diff.
                if builds && status != CheckStatus::TimedOut {
                    let (_, checks, graph) = check_job(state, job, &vm, &[]).await;
                    let _ = write!(outcome.log, "\n\nChecks:\n{checks}");
                    outcome.build_graph = graph;
                }
                return Ok(outcome);
            }
        };
        let changes = baseline.map(|old| compare(old, &manifest));
        if !builds {
            let status = match has_eval_error(&manifest, &job.target_system) {
                true => CheckStatus::Failed,
                false => CheckStatus::Passed,
            };
            let outcome = Outcome::without_manifest(status, log);
            return Ok(outcome.with_manifest(&manifest, changes.as_deref())?);
        }
        let project = &checkout.project;
        let plan = plan_builds(state, project, job, &manifest, changes.as_deref(), true).await?;
        log.push_str(&plan.note);
        let (status, build_graph) =
            build_bookmark(state, runner, &vm, project, job, &manifest, &plan, &mut log).await?;
        let mut outcome = Outcome::without_manifest(status, log);
        outcome.build_graph = build_graph;
        Ok(outcome.with_manifest(&manifest, changes.as_deref())?)
    }
    .await;
    vm.close().await;
    result
}

/// Builds what `plan` says and runs the checks, then does what [`finish_trunk_job`] does. Gives the
/// status and the build graph.
#[allow(clippy::too_many_arguments)]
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
    let (mut status, checks, build_graph) = check_job(state, job, vm, &packages).await;
    log.push_str(&checks);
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
            let max = RunnerFileKind::Scip.max_bytes();
            let index = guest::build_scip(vm, build, &file, max).await;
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
    }
    let status = finish_trunk_job(state, project, job, manifest, status, artifacts, log).await?;
    Ok((status, build_graph))
}

/// A store path a trunk build published: enough to pin it as a release download and construct its
/// runtime closure snapshot.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Published {
    pub(super) store_path: String,
    pub(super) nar_hash: String,
    pub(super) nar_sha256: String,
    pub(super) nar_size: i64,
    pub(super) deriver: Option<String>,
    pub(super) references: Vec<String>,
}

impl Published {
    /// What the binary cache has with the unsigned `narinfo`, whose NAR is the asset `nar`.
    fn held(narinfo: &str, nar: String) -> anyhow::Result<Self> {
        let export = nix_cache::Export::from_narinfo(narinfo)?;
        Ok(Self {
            store_path: export.store_path,
            nar_hash: export.nar_hash,
            // An asset is named by the SHA-256 of its bytes.
            nar_sha256: nar,
            nar_size: saturating_i64(export.nar_size),
            deriver: export.deriver,
            references: export.references,
        })
    }
}

/// Exports the built packages and their runtime closures from the guest and publishes them to
/// the project's Nix binary cache. The host validates the whole export (hashes, sizes,
/// references) before it stores any of it, then publishes one NAR at a time; a failure is reported
/// in the build log, never silently. Returns the log and the entries that were published.
async fn publish_cache(
    runner: &Runner,
    guest: &PreparedGuest,
    project: &Project,
    packages: &[&str],
) -> (String, Vec<Published>) {
    let mut log = String::new();
    let file = match guest::export_cache(runner, guest, packages).await {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export failed: {error:#}");
            return (log, Vec::new());
        }
    };
    let bundle = match blocking(move || Bundle::open(file)).await {
        Ok(bundle) => Arc::new(bundle),
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export rejected: {error:#}");
            return (log, Vec::new());
        }
    };
    publish_bundle(project, bundle).await
}

/// Publishes the entries of a validated export, as [`publish_cache`] says. Gives none if one could not
/// be stored, as a package without all of its closure is of no use. A later job tries it again.
pub(super) async fn publish_bundle(
    project: &Project,
    bundle: Arc<Bundle>,
) -> (String, Vec<Published>) {
    let mut log = String::new();
    let mut published = Vec::with_capacity(bundle.len());
    for index in 0..bundle.len() {
        let source = bundle.clone();
        let entry = match blocking(move || source.entry(index)).await {
            Ok(entry) => entry,
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not read the export: {error:#}"
                );
                return (log, Vec::new());
            }
        };
        let export = entry.export();
        match nix_cache::publish(&project.storage, project.id, &entry).await {
            // What the cache holds, which may be an earlier build of the same path.
            Ok(stored) => published.push(Published {
                store_path: stored.export.store_path,
                nar_hash: stored.export.nar_hash,
                nar_sha256: stored.nar_sha256,
                nar_size: saturating_i64(stored.export.nar_size),
                deriver: export.deriver.clone(),
                references: stored.export.references,
            }),
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not publish {}: {error}",
                    export.store_path
                );
                return (log, Vec::new());
            }
        }
    }
    let _ = writeln!(
        log,
        "\nNix binary cache: published {} store path(s).",
        published.len()
    );
    (log, published)
}

/// Runs `work`, which hashes or reads files, on a blocking thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Whether `path` is the output `out` of the derivation `drv`, whose name has no suffix, unlike
/// that of `dev` or `man`. Every closure of a package is of the same output, so that closures of
/// different commits compare.
fn is_main_output(drv: &str, path: &str) -> bool {
    let name = nix_store::parse(path).map(|(_, name)| name);
    let built = nix_store::parse(drv).and_then(|(_, name)| name.strip_suffix(".drv"));
    name.is_some() && name == built
}

/// Records the outputs of `manifest`'s packages in `published` as this commit's builds, keyed by
/// attribute and system. Only a top-level package output is recorded: its deriver is the
/// manifest output's derivation, so runtime-closure entries (which share no such deriver) are
/// skipped.
pub(super) async fn record_published(
    (storage, project): (&Storage, StorageProjectId),
    commit: &str,
    manifest: &Manifest,
    published: &[Published],
) -> anyhow::Result<()> {
    let builds: Vec<BuildArtifact> = manifest
        .outputs
        .iter()
        .filter(|output| {
            output.kind == PACKAGES || (output.kind == DEV_SHELLS && output.name == "default")
        })
        .filter_map(|output| {
            let system = output.system.as_deref()?;
            let derivation = output.derivation.as_deref()?;
            // Another one of its outputs, such as `dev`, never stands for the package.
            let main = manifest.main_output(derivation);
            let entry = published.iter().find(|entry| match main {
                Some(main) => entry.store_path == main,
                None => {
                    entry.deriver.as_deref() == Some(derivation)
                        && is_main_output(derivation, &entry.store_path)
                }
            })?;
            Some(BuildArtifact {
                kind: output.kind.clone(),
                attr: output.name.clone(),
                system: system.to_owned(),
                store_path: entry.store_path.clone(),
                nar_hash: entry.nar_hash.clone(),
                nar_sha256: entry.nar_sha256.clone(),
                nar_size: entry.nar_size,
            })
        })
        .collect();
    if builds.is_empty() {
        return Ok(());
    }
    let now = now_millis();
    storage
        .record_builds(project, commit, &builds, now)
        .await
        .context("record the build's outputs")?;
    let graph: std::collections::HashMap<&str, (u64, &[String])> = published
        .iter()
        .filter_map(|entry| {
            let size = u64::try_from(entry.nar_size).ok()?;
            Some((
                entry.store_path.as_str(),
                (size, entry.references.as_slice()),
            ))
        })
        .collect();
    let snapshots: Vec<(String, String, String)> = builds
        .iter()
        .filter_map(|build| {
            let snap = ClosureSnapshot::from_closure_graph(&build.store_path, &graph)?;
            let json = snap.to_json()?;
            let key_attr = if build.kind == DEV_SHELLS {
                format!("devShells.{}", build.attr)
            } else {
                build.attr.clone()
            };
            Some((key_attr, build.system.clone(), json))
        })
        .collect();
    if !snapshots.is_empty() {
        storage
            .record_closure_snapshots(project, commit, &snapshots, now)
            .await
            .context("record the build's closure snapshots")?;
    }
    Ok(())
}

/// Records what a job of `commit` published, and which derivations are in the binary cache with all their
/// outputs now. Those of `attempted` that are not have failed once more. Gives whether there was any.
async fn record_exports(
    (storage, project): (&Storage, StorageProjectId),
    commit: &str,
    manifest: &Manifest,
    attempted: &[CacheAttempt],
    published: &[Published],
) -> anyhow::Result<bool> {
    record_published((storage, project), commit, manifest, published).await?;
    let held: HashSet<&str> = published
        .iter()
        .map(|entry| entry.store_path.as_str())
        .collect();
    // The closure of another package can bring some of its outputs, but not all.
    let complete: BTreeSet<&str> = manifest
        .drv_outputs
        .keys()
        .filter(|derivation| {
            manifest
                .outputs_of(derivation)
                .is_some_and(|outputs| outputs.iter().all(|path| held.contains(path.as_str())))
        })
        .map(String::as_str)
        .collect();
    // A remote runner says what it attempted.
    let failed: BTreeMap<&str, &str> = attempted
        .iter()
        .filter(|attempt| {
            !complete.contains(attempt.derivation.as_str())
                && manifest
                    .outputs
                    .iter()
                    .any(|output| output.derivation.as_ref() == Some(&attempt.derivation))
        })
        .map(|attempt| {
            let error = attempt.error.as_deref();
            let error = error.unwrap_or("It was added, but maybe not with all of its outputs.");
            let start = error.len().saturating_sub(MAX_EXPORT_ERROR_BYTES);
            // The end of a log says most.
            let error = &error[error.ceil_char_boundary(start)..];
            (attempt.derivation.as_str(), error)
        })
        .collect();
    storage
        .record_exports(project, &complete, &failed, now_millis())
        .await?;
    Ok(!complete.is_empty() || !failed.is_empty())
}

/// The packages for the system of `of`, and the dev shell if the project caches it, that the binary cache
/// lacks, in the order to add them. Records those of the commit that it has and no job recorded.
async fn missing_from_cache(
    state: &AppState,
    (storage, project): (&Storage, StorageProjectId),
    of: CacheTarget<'_>,
    manifest: &Manifest,
) -> anyhow::Result<Vec<String>> {
    let shells = project_caches_dev_shells(&state.db, of.project_id).await?;
    let wanted = packages_to_build(manifest, None, of.system, shells)
        .into_iter()
        .map(|drv| (drv.to_owned(), manifest.outputs_of(drv)))
        .collect();
    let (missing, unrecorded) = storage.missing_exports(project, &wanted).await?;
    if !unrecorded.is_empty() {
        let mut held = Vec::new();
        for (narinfo, nar) in unrecorded.into_iter().flat_map(|(_, paths)| paths) {
            held.push(Published::held(&narinfo, nar)?);
        }
        record_exports((storage, project), of.commit, manifest, &[], &held).await?;
    }
    Ok(missing)
}

/// Queues what [`queue_cache_jobs`] does for trunk's newest push of every project, for what no job is about to
/// add: a server that stopped between two jobs left that.
pub(crate) async fn queue_missing_cache_jobs(state: &AppState) -> Result<(), DbErr> {
    let pushes = state
        .db
        .query_all_raw(statement(
            "SELECT project_id, max(id) FROM sandbox_jobs WHERE kind = 'trunk' GROUP BY project_id",
            [],
        ))
        .await?;
    for push in pushes {
        let (project, id): (ProjectId, i64) =
            (push.try_get_by_index(0)?, push.try_get_by_index(1)?);
        if let Err(error) = queue_cache_jobs(state, &project, id, false).await {
            tracing::warn!(
                project = project.as_str(),
                "could not look for packages that the binary cache lacks: {error:#}"
            );
        }
    }
    Ok(())
}

/// Queues the job after a cache job of `project` that is over, if trunk's newest push still lacks something.
async fn queue_next_cache_job(state: &AppState, project: &ProjectId) -> anyhow::Result<()> {
    let newest = "SELECT max(id) FROM sandbox_jobs WHERE project_id = ? AND kind = 'trunk'";
    let newest = state
        .db
        .query_one_raw(statement(newest, [project.as_str().into()]));
    let newest = newest
        .await?
        .map(|row| row.try_get_by_index::<Option<i64>>(0));
    match newest.transpose()?.flatten() {
        Some(id) => queue_cache_jobs(state, project, id, false).await,
        None => Ok(()),
    }
}

/// Queues jobs that add what the binary cache lacks of trunk, once the push that the trunk job `id` is of has
/// no job left that waits or runs. Its effects are queued then, so they come first. `built` says that it was
/// just built: then those that came to nothing before don't count.
pub(super) async fn queue_cache_jobs(
    state: &AppState,
    project: &ProjectId,
    id: i64,
    built: bool,
) -> anyhow::Result<()> {
    #[derive(FromQueryResult)]
    struct Build {
        commit_id: String,
        target_system: String,
        status: CheckStatus,
        pending: bool,
        manifest: Option<String>,
    }
    let builds = Build::find_by_statement(statement(
        format!(
            "SELECT j.commit_id, j.target_system, j.status, j.manifest,
                    j.status = 'running' OR (j.status = 'queued' AND NOT {}) AS pending
             FROM sandbox_jobs own JOIN sandbox_jobs j
                 ON j.project_id = own.project_id AND j.kind = own.kind
                 AND CAST(j.job_key AS INTEGER) = CAST(own.job_key AS INTEGER)
             WHERE own.id = ? AND own.kind = 'trunk'",
            super::ci_runners::abandoned(state.ci.is_some())
        ),
        [id.into()],
    ))
    .all(&state.db)
    .await?;
    if builds.iter().any(|build| build.pending) {
        return Ok(());
    }
    for build in builds {
        let of = CacheTarget {
            project_id: project,
            commit: &build.commit_id,
            system: &build.target_system,
        };
        let Some(manifest) = build
            .manifest
            .filter(|_| build.status == CheckStatus::Passed)
        else {
            continue;
        };
        // Without opening the project: this looks at those that nobody uses too.
        if !wants_cache_job(&state.db, of, built).await? {
            continue;
        }
        let storage_id = StorageProjectId::new(*project.uuid().as_bytes());
        let held = (state.registry.storage(), storage_id);
        let manifest = decode_stored_manifest(&manifest)?;
        queue_cache_job(state, held, of, built, &manifest).await?;
    }
    Ok(())
}

/// The flake whose packages belong in the binary cache.
#[derive(Clone, Copy)]
struct CacheTarget<'a> {
    project_id: &'a ProjectId,
    commit: &'a str,
    system: &'a str,
}

impl<'a> From<&'a Job> for CacheTarget<'a> {
    fn from(job: &'a Job) -> Self {
        Self {
            project_id: &job.project_id,
            commit: &job.commit_id,
            system: &job.target_system,
        }
    }
}

/// Whether a job may add to the binary cache what it lacks of the flake `of`: it is still trunk's, no other
/// job does so now, and nobody clears the build cache
/// ([`hold_cache_jobs`](super::ci_runners::hold_cache_jobs)). Unless trunk was just `built`, none may wait
/// either, and the last [`MAX_CACHE_FAILURES`] must not all have come to nothing.
async fn wants_cache_job(
    db: &impl ConnectionTrait,
    of: CacheTarget<'_>,
    built: bool,
) -> Result<bool, DbErr> {
    let wanted = statement(
        "SELECT 1 WHERE ?3 = (SELECT commit_id FROM sandbox_jobs
                              WHERE project_id = ?1 AND kind = 'trunk' AND target_system = ?2
                              ORDER BY id DESC LIMIT 1)
             AND NOT EXISTS (SELECT 1 FROM sandbox_jobs
                             WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2
                                 AND commit_id = ?3 AND (status = 'running'
                                     OR (NOT ?4 AND (status = 'queued' OR cache_failures >= ?5))))
             AND NOT EXISTS (SELECT 1 FROM ci_projects WHERE project_id = ?1 AND cache_held = 1)",
        [
            of.project_id.as_str().into(),
            of.system.into(),
            of.commit.into(),
            built.into(),
            MAX_CACHE_FAILURES.into(),
        ],
    );
    Ok(db.query_one_raw(wanted).await?.is_some())
}

/// Queues a job that adds what the binary cache lacks of the flake `manifest`, if it [may](wants_cache_job).
/// It takes the place of those before it.
async fn queue_cache_job(
    state: &AppState,
    (storage, project): (&Storage, StorageProjectId),
    of: CacheTarget<'_>,
    built: bool,
    manifest: &Manifest,
) -> anyhow::Result<()> {
    if missing_from_cache(state, (storage, project), of, manifest)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    let txn = state.db.begin_with_options(immediate()).await?;
    if !wants_cache_job(&txn, of, built).await? {
        return Ok(());
    }
    let values = [
        of.project_id.as_str().into(),
        of.system.into(),
        of.commit.into(),
        built.into(),
    ];
    // The number after the last job makes the key unique.
    txn.execute_raw(statement(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, cache_failures)
         SELECT ?1, 'cache', (SELECT max(id) + 1 FROM sandbox_jobs) || ':' || ?2, ?3, ?2,
                CASE WHEN ?4 THEN 0 ELSE coalesce((
                    SELECT max(cache_failures) FROM sandbox_jobs
                    WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2
                        AND commit_id = ?3), 0) END",
        values.clone(),
    ))
    .await?;
    let [project_id, system, ..] = values;
    txn.execute_raw(statement(
        "DELETE FROM sandbox_jobs
         WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2 AND status <> 'running'
             AND id < (SELECT max(id) FROM sandbox_jobs WHERE project_id = ?1 AND kind = 'cache'
                       AND target_system = ?2)",
        [project_id, system],
    ))
    .await?;
    txn.commit().await?;
    state.runner_hub.notify_jobs();
    Ok(())
}

/// Records what a cache job that `attempted` some derivations left in the binary cache. Gives whether any of
/// them counts. Another job follows for the rest once this one is over. That ends, as a derivation counts only
/// a few times, and so do jobs in which none does.
pub(super) async fn finish_cache_job(
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    attempted: &[CacheAttempt],
    published: &[Published],
    log: &mut String,
) -> anyhow::Result<bool> {
    let held = (&*project.storage, project.id);
    let progress = record_exports(held, &job.commit_id, manifest, attempted, published).await?;
    let _ = writeln!(log, "Tried {} derivation(s).", attempted.len());
    Ok(progress)
}

async fn run_cache_job(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome::without_manifest(
            CheckStatus::Passed,
            ci::NO_FLAKE.into(),
        ));
    }
    let access = CacheAccess::ReadWrite;
    let vm = guest::start(
        state,
        runner,
        &checkout,
        Some(job.id),
        job.bookmark.as_deref(),
        access,
    )
    .await?;
    let result = fill_cache(state, runner, &vm, &checkout.project, job).await;
    vm.close().await;
    result
}

/// Adds to the binary cache what it lacks of the flake in `vm`, one derivation at a time. Stops early when
/// more urgent jobs wait, as this one has the only slot.
async fn fill_cache(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    project: &Project,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let (manifest, mut log) = match evaluate(vm).await {
        Ok(evaluated) => evaluated,
        Err((status, error)) => return Ok(Outcome::without_manifest(status, error)),
    };
    let plan = plan_builds(state, project, job, &manifest, None, false).await?;
    log.push_str(&plan.note);
    let limits = JobLimits::default();
    let started = Instant::now();
    let mut attempted = Vec::new();
    let mut published = Vec::new();
    for (index, derivation) in plan.packages.iter().enumerate() {
        let stop = if started.elapsed() >= Duration::from_secs(limits.cache_total_secs) {
            Some("The time is up")
        } else {
            let stop = index > 0 && must_make_room(state, runner, job).await;
            stop.then_some("Other work goes first")
        };
        if let Some(reason) = stop {
            let left = plan.packages.len() - index;
            let _ = writeln!(
                log,
                "{reason}; {left} derivation(s) are left for the next run."
            );
            break;
        }
        let limit = Duration::from_secs(limits.optional_build_secs);
        let error = match guest::build(vm, derivation, limit).await {
            Ok(()) => {
                let (lines, added) = publish_cache(runner, vm, project, &[derivation]).await;
                log.push_str(&lines);
                let failed = added.is_empty().then(|| lines.trim().to_owned());
                published.extend(added);
                failed
            }
            Err(error) => {
                let _ = writeln!(log, "{derivation}: {error:#}");
                Some(format!("It does not build: {error:#}"))
            }
        };
        if error.is_some() && index > 0 {
            // Perhaps the VM is at fault.
            log.push_str("The next run tries it in a new VM.\n");
            break;
        }
        attempted.push(CacheAttempt {
            derivation: derivation.clone(),
            error,
        });
    }
    let progress =
        finish_cache_job(project, job, &manifest, &attempted, &published, &mut log).await?;
    Ok(Outcome {
        progress,
        ..Outcome::without_manifest(CheckStatus::Passed, log)
    })
}

/// Maximum changed packages built during a proposal check for closure & CVE diffing (§9),
/// keeping proposal check runtime bounded.
const MAX_PROPOSAL_PACKAGES: usize = 16;

/// What a check of a proposal with `manifest` builds: the packages for `system` that differ from
/// trunk's, in the order of the flake.
pub(super) async fn plan_proposal(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    commit: &str,
    manifest: &Manifest,
    system: &str,
) -> BuildPlan {
    let base = async {
        let snapshot = state.registry.snapshot(&project.key).await.ok()?;
        let commit = snapshot.resolve(commit).await.ok()?;
        let base = impact_base(&snapshot, &commit).await.ok()?.hex();
        let saved = saved_manifest_for_commit(&state.db, project_id.as_str(), &base).await;
        decode_stored_manifest(&saved.ok()??).ok()
    };
    // Without the evaluation of the base, every package may have changed.
    let changes = base.await.map(|before| compare(&before, manifest));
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
    plan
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

pub(super) async fn saved_manifest_for_commit(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
) -> Result<Option<String>, DbErr> {
    db.query_one_raw(statement(
        "SELECT manifest FROM sandbox_jobs
         WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
         AND status IN ('passed', 'failed', 'timed_out') AND manifest IS NOT NULL
         ORDER BY id DESC LIMIT 1",
        [project.into(), commit.into()],
    ))
    .await?
    .map(|row| row.try_get_by_index(0))
    .transpose()
}

/// The manifest a finished job of `project` saved for `commit` under the guest image `image`. It
/// depends on nothing else, so it equals what a new evaluation would give, whether or not the
/// job's builds then passed. A job that ended in an error may have had a broken guest, so its
/// manifest does not count.
async fn saved_manifest(
    db: &DatabaseConnection,
    project: &str,
    commit: &str,
    image: &str,
) -> Result<Option<String>, DbErr> {
    db.query_one_raw(statement(
        "SELECT manifest FROM sandbox_jobs
         WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
         AND status IN ('passed', 'failed', 'timed_out') AND image_id = ? AND manifest IS NOT NULL
         ORDER BY id DESC LIMIT 1",
        [project.into(), commit.into(), image.into()],
    ))
    .await?
    .map(|row| row.try_get_by_index(0))
    .transpose()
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
    match saved_manifest(&state.db, job.project_id.as_str(), commit, image).await? {
        Some(saved) => {
            decode_stored_manifest(&saved).context("Could not read the saved evaluation")
        }
        None => evaluate_baseline(state, runner, job, commit).await,
    }
}

async fn evaluate_baseline(
    state: &AppState,
    runner: &Runner,
    job: &Job,
    commit: &str,
) -> anyhow::Result<Manifest> {
    let checkout = ci::export_source(state, &job.project_id, commit).await?;
    if !checkout.has_nix_entrypoint()? {
        return Ok(Manifest::default());
    }
    // Use the same mount path as the new revision: the path participates in Nix identities. And the same
    // bookmark, or effects would seem to change with the branch.
    let vm = guest::start(
        state,
        runner,
        &checkout,
        Some(job.id),
        job.bookmark.as_deref(),
        CacheAccess::Read,
    )
    .await?;
    let result = async {
        evaluate(&vm)
            .await
            .map(|(manifest, _)| manifest)
            .map_err(|(_, log)| anyhow::anyhow!(log))
    }
    .await;
    vm.close().await;
    result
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

fn compute_nixos_diffs(before: &Manifest, after: &Manifest) -> Vec<NixosHostDiff> {
    let mut diffs = Vec::new();
    for (host, after_summary) in &after.nixos_summaries {
        let Some(before_summary) = before.nixos_summaries.get(host) else {
            continue;
        };
        let system = after
            .outputs
            .iter()
            .find(|o| o.kind == "nixosConfigurations" && o.name == *host)
            .and_then(|o| o.system.as_deref());
        if let Some(diff) = NixosHostDiff::between(host, system, before_summary, after_summary) {
            diffs.push(diff);
        }
    }
    diffs
}

async fn project_caches_dev_shells(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> Result<bool, DbErr> {
    db.query_one_raw(statement(
        "SELECT cache_dev_shells FROM projects WHERE id = ?",
        [project_id.as_str().into()],
    ))
    .await?
    .map_or(Ok(false), |row| row.try_get_by_index(0))
}

#[treat::schema]
pub struct DevShellCacheSetting {
    pub cache_dev_shells: bool,
    pub can_maintain: bool,
}

/// Returns whether a project automatically caches `devShells.<system>.default` on trunk builds.
#[treat::rpc(browser)]
pub async fn project_dev_shell_cache_setting(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<DevShellCacheSetting> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let cache_dev_shells = project_caches_dev_shells(&state.db, &project.id).await?;
    let can_maintain =
        crate::server::projects::can_maintain(&state.db, &project.id, viewer.user()).await?;
    Ok(DevShellCacheSetting {
        cache_dev_shells,
        can_maintain,
    })
}

/// Toggles automatic `devShells.<system>.default` binary caching on trunk builds (maintainers).
#[treat::rpc(browser)]
pub async fn set_project_dev_shell_cache(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    enabled: bool,
) -> ApiResult<DevShellCacheSetting> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    if !crate::server::projects::can_maintain(&state.db, &project.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can update binary cache settings",
        ));
    }
    state
        .db
        .execute_raw(statement(
            "UPDATE projects SET cache_dev_shells = ? WHERE id = ?",
            [enabled.into(), project.id.as_str().into()],
        ))
        .await?;
    Ok(DevShellCacheSetting {
        cache_dev_shells: enabled,
        can_maintain: true,
    })
}

fn output_key(output: &FlakeOutput) -> (&str, Option<&str>, &str) {
    (&output.kind, output.system.as_deref(), &output.name)
}

async fn has_regular_file(snapshot: &Snapshot, id: &CommitId, path: &str) -> ApiResult<bool> {
    let repo_path = RepoPathBuf::from_internal_string(path).expect("valid static repo path");
    Ok(matches!(
        snapshot.read_path(id, &repo_path, Some(1)).await?,
        PathRead::File(file) if file.kind == EntryKind::File
    ))
}

async fn has_evaluable_nix(snapshot: &Snapshot, id: &CommitId) -> ApiResult<bool> {
    if has_regular_file(snapshot, id, "flake.nix").await? {
        return Ok(true);
    }
    if has_regular_file(snapshot, id, ".tack/pins.toml").await?
        && (has_regular_file(snapshot, id, "ci.nix").await?
            || has_regular_file(snapshot, id, "default.nix").await?)
    {
        return Ok(true);
    }
    Ok(false)
}

pub(super) fn parse_manifest(bytes: &[u8]) -> anyhow::Result<Manifest> {
    let mut manifest: Manifest = serde_json::from_slice::<RawManifest>(bytes)
        .context("Invalid flake output manifest")?
        .into();
    // Bound both the DOM size and the later argv. Never pass arbitrary guest strings as options.
    ensure!(
        manifest.outputs.len() <= MAX_OUTPUTS,
        "Flake exposes more than {MAX_OUTPUTS} outputs"
    );
    for output in &mut manifest.outputs {
        ensure!(
            output.kind.len() <= 64
                && output.name.len() <= 256
                && output.system.as_ref().is_none_or(|s| s.len() <= 64),
            "Invalid flake output name"
        );
        if let Some(error) = &mut output.error {
            let trimmed = error.trim();
            if trimmed.is_empty() {
                output.error = None;
            } else {
                *error = truncate_utf8(trimmed, MAX_OUTPUT_ERROR_BYTES);
            }
        }
        if output.error.is_some() {
            ensure!(
                output.derivation.is_none() && output.fingerprint.is_none(),
                "Errored flake output cannot also carry a derivation or fingerprint"
            );
        } else if let Some(drv) = output.derivation.as_deref() {
            ensure!(
                nix_store::is_drv_path(drv),
                "Invalid derivation path in flake output"
            );
        } else {
            ensure!(
                output.kind != PACKAGES,
                "Flake package has no derivation path"
            );
        }
    }
    if manifest.outputs.iter().any(|o| o.error.is_some()) {
        manifest.eval_status = EvalStatus::Partial;
    }
    ensure!(
        manifest
            .description
            .as_ref()
            .is_none_or(|s| s.len() <= MAX_DESCRIPTION_BYTES),
        "Flake description exceeds {MAX_DESCRIPTION_BYTES} bytes"
    );
    manifest
        .outputs
        .sort_unstable_by(|a, b| output_key(a).cmp(&output_key(b)));
    ensure!(
        !manifest
            .outputs
            .windows(2)
            .any(|pair| output_key(&pair[0]) == output_key(&pair[1])),
        "Duplicate flake output"
    );
    let named: HashSet<&str> = manifest
        .outputs
        .iter()
        .filter_map(|output| output.derivation.as_deref())
        .collect();
    manifest.drv_outputs.retain(|derivation, outputs| {
        named.contains(derivation.as_str())
            && (1..=MAX_DRV_OUTPUTS).contains(&outputs.len())
            && outputs.iter().all(|(name, path)| {
                name.len() <= 64 && path.as_deref().is_none_or(nix_store::is_store_path)
            })
    });
    manifest.drvs.retain(|path, _| nix_store::is_drv_path(path));
    if manifest.drvs.len() > 64 {
        manifest.drvs = manifest.drvs.into_iter().take(64).collect();
    }
    Ok(manifest)
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

/// Each output of `manifest` by its key, with its derivation (or fingerprint) as its identity.
fn identities(manifest: &Manifest) -> BTreeMap<(&str, Option<&str>, &str), Option<&str>> {
    manifest
        .outputs
        .iter()
        .map(|o| {
            (
                output_key(o),
                o.derivation.as_deref().or(o.fingerprint.as_deref()),
            )
        })
        .collect()
}

pub(super) fn compare(old: &Manifest, new: &Manifest) -> Vec<FlakeChange> {
    let before = identities(old);
    let after = identities(new);
    let entry = |(kind, system, name): (&str, Option<&str>, &str), change| FlakeChange {
        kind: kind.to_owned(),
        system: system.map(str::to_owned),
        name: name.to_owned(),
        change,
        closure_diff: None,
        drv_diff: None,
        drv_diff_note: None,
    };
    // Many outputs can name the same derivation. Only the first one gets its diff.
    let mut diffs: BTreeMap<(&str, &str), String> = BTreeMap::new();
    let mut room = MAX_DRV_DIFF_BYTES;
    let mut result = Vec::new();
    for (&key, drv) in &after {
        match before.get(&key) {
            None => result.push(entry(key, Change::Added)),
            Some(previous) if previous != drv => {
                let mut change = entry(key, Change::Modified);
                if let (Some(old_drv), Some(new_drv)) = (*previous, *drv)
                    && let Some((a, b)) = old.drvs.get(old_drv).zip(new.drvs.get(new_drv))
                {
                    if let Some(note) = diffs.get(&(old_drv, new_drv)) {
                        change.drv_diff_note = Some(note.clone());
                    } else {
                        let diff = DrvDiff::between(a, b);
                        let size = serde_json::to_vec(&diff).map_or(usize::MAX, |json| json.len());
                        let note = if size <= room {
                            room -= size;
                            change.drv_diff = Some(diff);
                            let system = key.1.map(|system| format!(".{system}"));
                            let system = system.unwrap_or_default();
                            format!(
                                "The derivation changed as that of {}{system}.{}.",
                                key.0, key.2
                            )
                        } else {
                            let note =
                                "Too much changed to show how the derivation did.".to_owned();
                            change.drv_diff_note = Some(note.clone());
                            note
                        };
                        diffs.insert((old_drv, new_drv), note);
                    }
                }
                result.push(change);
            }
            Some(_) => (),
        }
    }
    result.extend(
        before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .map(|&key| entry(key, Change::Removed)),
    );
    result
        .sort_unstable_by(|a, b| (&a.kind, &a.system, &a.name).cmp(&(&b.kind, &b.system, &b.name)));
    result
}

pub(super) fn packages_to_build<'a>(
    manifest: &'a Manifest,
    changes: Option<&[FlakeChange]>,
    target_system: &str,
    cache_dev_shells: bool,
) -> Vec<&'a str> {
    let changed: Option<HashSet<(&str, &str)>> = changes.map(|changes| {
        changes
            .iter()
            .filter(|change| {
                is_built(
                    &change.kind,
                    &change.name,
                    change.system.as_deref(),
                    target_system,
                    cache_dev_shells,
                ) && change.change != Change::Removed
            })
            .map(|change| (change.kind.as_str(), change.name.as_str()))
            .collect()
    });
    let mut packages: Vec<_> = manifest
        .outputs
        .iter()
        .filter(|output| {
            is_built(
                &output.kind,
                &output.name,
                output.system.as_deref(),
                target_system,
                cache_dev_shells,
            ) && changed
                .as_ref()
                .is_none_or(|names| names.contains(&(output.kind.as_str(), output.name.as_str())))
        })
        .filter_map(|output| output.derivation.as_deref())
        .collect();
    packages.sort_unstable();
    packages.dedup();
    packages
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};

    fn manifest(packages: &[(&str, &str, &str)]) -> Manifest {
        Manifest {
            stats: None,
            description: None,
            eval_status: EvalStatus::Complete,
            drv_outputs: BTreeMap::new(),
            drvs: BTreeMap::new(),
            graph: DrvGraph::default(),
            nixos_summaries: BTreeMap::new(),
            outputs: packages
                .iter()
                .map(|(system, name, derivation)| FlakeOutput {
                    kind: PACKAGES.into(),
                    system: Some((*system).into()),
                    name: (*name).into(),
                    derivation: Some((*derivation).into()),
                    fingerprint: None,
                    error: None,
                    cached_store_path: None,
                    cached_nar_size: None,
                    closure_size: None,
                    closure_paths: None,
                    cache_error: None,
                })
                .collect(),
        }
    }

    #[test]
    fn changes_use_derivation_identity_and_build_only_added_or_changed_local_packages() {
        let linux = BUILD_SYSTEM;
        let old = manifest(&[
            (linux, "tool", "old"),
            (linux, "stable", "same"),
            (linux, "removed", "gone"),
        ]);
        let new = manifest(&[
            (linux, "tool", "new"),
            (linux, "stable", "same"),
            (linux, "alias", "new"),
            ("aarch64-linux", "cross", "cross"),
        ]);
        let changes = compare(&old, &new);
        assert_eq!(
            changes
                .iter()
                .map(|change| (&*change.name, &change.change))
                .collect::<Vec<_>>(),
            vec![
                ("cross", &Change::Added),
                ("alias", &Change::Added),
                ("removed", &Change::Removed),
                ("tool", &Change::Modified),
            ]
        );
        assert_eq!(
            packages_to_build(&new, Some(&changes), BUILD_SYSTEM, false),
            ["new"]
        );
        assert_eq!(
            packages_to_build(&new, Some(&compare(&new, &new)), BUILD_SYSTEM, false),
            Vec::<&str>::new()
        );
        assert_eq!(
            packages_to_build(&new, None, BUILD_SYSTEM, false),
            ["new", "same"]
        );
        assert_eq!(
            packages_to_build(&new, Some(&changes), "aarch64-linux", false),
            ["cross"]
        );
    }

    #[test]
    fn caches_default_dev_shell_only_when_enabled() {
        let data = br#"{"description":null,"outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/00000000000000000000000000000000-pkg.drv","fingerprint":null},
            {"kind":"devShells","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/11111111111111111111111111111111-shell.drv","fingerprint":null},
            {"kind":"devShells","system":"x86_64-linux","name":"extra",
             "derivation":"/nix/store/22222222222222222222222222222222-extra.drv","fingerprint":null}
        ]}"#;
        let manifest = parse_manifest(data).unwrap();
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, true),
            [
                "/nix/store/00000000000000000000000000000000-pkg.drv",
                "/nix/store/11111111111111111111111111111111-shell.drv",
            ]
        );
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-pkg.drv"]
        );
    }

    #[test]
    fn decodes_the_guest_manifest_with_nullable_fields() {
        let data = br#"{"description":null,"outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"default",
             "derivation":"/nix/store/00000000000000000000000000000000-demo.drv","fingerprint":null},
            {"kind":"apps","system":"x86_64-linux","name":"default","derivation":null,
             "fingerprint":"/nix/store/00000000000000000000000000000000-demo/bin/demo"}
        ]}"#;
        let manifest = parse_manifest(data).unwrap();
        assert_eq!(
            packages_to_build(&manifest, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-demo.drv"]
        );
        assert_eq!(
            manifest.outputs[0].fingerprint.as_deref(),
            Some("/nix/store/00000000000000000000000000000000-demo/bin/demo")
        );
        assert_eq!(manifest.eval_status, EvalStatus::Complete);
    }

    #[test]
    fn parses_partial_failure_manifest_and_skips_errored_packages_from_builds() {
        let data = br#"{"description":"partial","eval_status":"partial","outputs":[
            {"kind":"packages","system":"x86_64-linux","name":"good",
             "derivation":"/nix/store/00000000000000000000000000000000-good.drv","fingerprint":null,"error":null},
            {"kind":"packages","system":"x86_64-linux","name":"broken",
             "derivation":null,"fingerprint":null,"error":"attribute missing foo"},
            {"kind":"checks","system":"aarch64-darwin","name":"*",
             "derivation":null,"fingerprint":null,"error":"darwin unavailable"}
        ]}"#;
        let parsed = parse_manifest(data).unwrap();
        assert_eq!(parsed.eval_status, EvalStatus::Partial);
        assert_eq!(parsed.outputs.len(), 3);
        assert_eq!(
            packages_to_build(&parsed, None, BUILD_SYSTEM, false),
            ["/nix/store/00000000000000000000000000000000-good.drv"]
        );
        let broken = parsed.outputs.iter().find(|o| o.name == "broken").unwrap();
        assert_eq!(broken.error.as_deref(), Some("attribute missing foo"));
        assert!(broken.derivation.is_none());
    }

    /// The tables other rows of `sandbox_jobs` refer to.
    async fn database() -> DatabaseConnection {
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
        ci::sync_schema(&db).await.unwrap();
        let saved = async |project: &str, commit: &str, image: &str| {
            saved_manifest(&db, project, commit, image).await.unwrap()
        };
        // The kind and status of a job, its image, and its manifest: whether it counts.
        for (index, (kind, status, image, manifest, counts)) in [
            ("trunk", "passed", Some("image"), Some("m"), true),
            ("trunk", "failed", Some("image"), Some("m"), true),
            ("trunk", "timed_out", Some("image"), Some("m"), true),
            ("eval", "passed", Some("image"), Some("m"), true),
            ("trunk", "passed", Some("other"), Some("m"), false),
            ("trunk", "passed", None, Some("m"), false),
            ("trunk", "failed", None, None, false),
            ("eval", "timed_out", Some("image"), None, false),
            ("trunk", "error", Some("image"), Some("m"), false),
            ("trunk", "queued", Some("image"), Some("m"), false),
            ("trunk", "running", Some("image"), Some("m"), false),
            ("proposal", "passed", Some("image"), Some("m"), false),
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
                    manifest.into(),
                ],
            ))
            .await
            .unwrap();
            let expected = counts.then(|| "m".to_owned());
            assert_eq!(saved("one", &commit, "image").await, expected, "{index}");
            assert_eq!(saved("two", &commit, "image").await, None, "{index}");
        }
        assert_eq!(saved("one", "commit", "image").await, None);
    }

    #[test]
    fn only_a_complete_evaluation_with_sound_counts_has_stats() {
        let stats = |stats: serde_json::Value, error: Option<&str>| {
            let manifest = serde_json::json!({
                "stats": stats,
                "outputs": [{ "kind": "checks", "system": BUILD_SYSTEM, "name": "a", "error": error }],
            });
            let manifest = parse_manifest(manifest.to_string().as_bytes()).unwrap();
            // The column holds them, so that the manifest does not depend on them.
            assert!(!serde_json::to_string(&manifest).unwrap().contains("thunks"));
            manifest.stats_json()
        };
        let good =
            serde_json::json!({ "allocated_bytes": 3, "thunks": 0, "function_calls": 1_i64 << 40 });
        let stored: EvalStats = serde_json::from_str(&stats(good.clone(), None).unwrap()).unwrap();
        assert_eq!(
            stored,
            EvalStats {
                allocated_bytes: 3,
                thunks: 0,
                function_calls: 1 << 40,
                duration_ms: None,
                peak_rss_bytes: None,
            }
        );
        assert_eq!(stats(good, Some("boom")), None);
        for bad in [
            serde_json::json!(null),
            serde_json::json!("x"),
            serde_json::json!({ "thunks": 1 }),
            serde_json::json!({ "allocated_bytes": -1, "thunks": 0, "function_calls": 0 }),
            serde_json::json!({ "allocated_bytes": 1_i64 << 53, "thunks": 0, "function_calls": 0 }),
            serde_json::json!({ "allocated_bytes": 1.5, "thunks": 0, "function_calls": 0 }),
        ] {
            assert_eq!(stats(bad.clone(), None), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn costs_are_compared_only_under_equal_conditions() {
        let db = database().await;
        ci::sync_schema(&db).await.unwrap();
        super::super::ci_runners::sync_schema(&db).await.unwrap();
        let stats = |count: i64| EvalStats {
            allocated_bytes: count,
            thunks: count,
            function_calls: count,
            duration_ms: None,
            peak_rss_bytes: None,
        };
        let insert = async |kind: &str,
                            commit: &str,
                            status: &str,
                            image: &str,
                            system: &str,
                            count| {
            db.execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, image_id, target_system, eval_stats)
                 VALUES ('one', ?1, ?2 || ?4 || ?5, ?2, ?3, ?4, ?5, ?6)",
                [
                    kind.into(),
                    commit.into(),
                    status.into(),
                    image.into(),
                    system.into(),
                    serde_json::to_string(&stats(count)).unwrap().into(),
                ],
            ))
            .await
            .unwrap();
        };
        let arm = "aarch64-linux";
        insert("trunk", "base", "failed", "new", BUILD_SYSTEM, 10).await;
        insert("trunk", "base", "passed", "new", arm, 20).await;
        insert("eval", "same", "passed", "new", BUILD_SYSTEM, 11).await;
        insert("eval", "arm", "passed", "new", arm, 21).await;
        insert("eval", "old-image", "passed", "old", BUILD_SYSTEM, 12).await;
        insert("eval", "broken", "error", "new", BUILD_SYSTEM, 13).await;
        for (head, expected) in [
            ("same", Some((10, 11))),
            ("arm", Some((20, 21))),
            ("old-image", None),
            ("broken", None),
            ("missing", None),
        ] {
            let expected = expected.map(|(before, after)| EvalCost {
                before: stats(before),
                after: stats(after),
            });
            assert_eq!(
                eval_cost(&db, "one", "base", head).await.unwrap(),
                expected,
                "{head}"
            );
            assert_eq!(
                eval_cost(&db, "two", "base", head).await.unwrap(),
                None,
                "{head}"
            );
        }
    }

    #[tokio::test]
    async fn proposal_evaluations_leave_the_queue_to_page_visits() {
        let f = crate::tests::fixture::ProjectFixture::new("alice/evals").await;
        let db = &f.state.db;
        let project = crate::server::proposals::rows::project_id(&*f.project().await);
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
    async fn an_upgraded_database_never_reuses_a_job_id() {
        let db = database().await;
        ci::sync_schema(&db).await.unwrap();
        let old = SANDBOX_JOBS_DDL
            .replace(" AUTOINCREMENT", "")
            .replace("IF NOT EXISTS ", "");
        db.execute_unprepared(&format!(
            "DROP TABLE sandbox_jobs; {old};
             INSERT INTO sandbox_jobs (id, project_id, kind, job_key, commit_id, log)
             VALUES (4, 'one', 'trunk', '4', 'c', 'kept'), (7, 'one', 'eval', '7', 'c', NULL);
             CREATE TABLE ci_debug_tokens (job_id INTEGER NOT NULL);
             INSERT INTO ci_debug_tokens VALUES (9)"
        ))
        .await
        .unwrap();
        let add = async |key: &str| -> i64 {
            let insert = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id)
                 VALUES ('one', 'eval', ?, 'c') RETURNING id";
            let row = db.query_one_raw(statement(insert, [key.into()])).await;
            row.unwrap().unwrap().try_get_by_index(0).unwrap()
        };
        ci::sync_schema(&db).await.unwrap();
        // A token still names the deleted job 9.
        assert_eq!(add("a").await, 10);
        db.execute_unprepared("DELETE FROM sandbox_jobs WHERE id > 4; DELETE FROM ci_debug_tokens")
            .await
            .unwrap();
        // Neither a later start nor another rebuild forgets.
        ci::sync_schema(&db).await.unwrap();
        assert_eq!(add("b").await, 11);
        db.execute_unprepared("DELETE FROM sandbox_jobs WHERE id > 4")
            .await
            .unwrap();
        crate::server::db::rebuild_table(&db, "sandbox_jobs", SANDBOX_JOBS_DDL, JOB_COLUMNS, &[])
            .await
            .unwrap();
        assert_eq!(add("c").await, 12);
        let kept = db
            .query_one_raw(statement("SELECT log FROM sandbox_jobs WHERE id = 4", []))
            .await;
        let kept: String = kept.unwrap().unwrap().try_get_by_index(0).unwrap();
        assert_eq!(kept, "kept");
    }

    #[tokio::test]
    async fn a_database_from_before_image_ids_keeps_its_jobs() {
        let db = database().await;
        db.execute_unprepared(
            "CREATE TABLE sandbox_jobs (
                 id INTEGER PRIMARY KEY,
                 project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
                 kind TEXT NOT NULL CHECK (kind IN ('trunk', 'proposal', 'eval')),
                 job_key TEXT NOT NULL,
                 commit_id TEXT NOT NULL,
                 before_commit TEXT,
                 proposal_id TEXT REFERENCES proposals (id) ON DELETE CASCADE,
                 proposal_number INTEGER,
                 status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'passed', 'failed', 'timed_out', 'error')),
                 manifest TEXT,
                 changes TEXT,
                 log TEXT,
                 UNIQUE (project_id, kind, job_key)
             );
             INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, manifest)
             VALUES ('one', 'trunk', '1', 'commit', 'passed', 'old')",
        )
        .await
        .unwrap();
        // Twice, as on every later start.
        ci::sync_schema(&db).await.unwrap();
        ci::sync_schema(&db).await.unwrap();
        let row = db
            .query_one_raw(statement("SELECT manifest, image_id FROM sandbox_jobs", []))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "old");
        assert_eq!(row.try_get_by_index::<Option<String>>(1).unwrap(), None);
        assert_eq!(
            saved_manifest(&db, "one", "commit", "image").await.unwrap(),
            None
        );

        // Verify widened CHECK constraints accept Phase 3/4 kinds and `superseded` status.
        for (kind, status, key) in [
            ("effect", "superseded", "eff-1"),
            ("scratch", "queued", "scr-1"),
            ("reproducibility", "queued", "rep-1"),
        ] {
            db.execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, bookmark, effect_name, no_supersede)
                 VALUES ('one', ?, ?, 'commit', ?, 'main', 'deploy', 0)",
                [kind.into(), key.into(), status.into()],
            ))
            .await
            .unwrap();
        }
    }

    /// An export of one NAR, built by `deriver`.
    fn bundle(store_path: &str, deriver: &str) -> Arc<Bundle> {
        use std::io::Write as _;
        let nar = b"nar";
        let hash = nix_cache::nar_hash(nar);
        let manifest = serde_json::json!({ "entries": [{ "nar_hash": hash, "nar_size": nar.len(),
            "store_path": store_path, "references": [], "deriver": deriver }] })
        .to_string();
        let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
        for (name, body) in [
            ("manifest.json".to_owned(), manifest.as_bytes()),
            (format!("nar/{hash}.nar"), nar),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, body).unwrap();
        }
        let mut file = tar.into_inner().unwrap();
        file.flush().unwrap();
        Arc::new(Bundle::open(file).unwrap())
    }

    #[tokio::test]
    async fn builds_are_published_to_the_project_they_were_made_from() {
        const HASH: &str = "00000000000000000000000000000000";
        let store_path = format!("/nix/store/{HASH}-tool");
        let derivation = format!("/nix/store/{HASH}-tool.drv");
        let manifest = manifest(&[(BUILD_SYSTEM, "tool", &derivation)]);
        for deleted in [false, true] {
            let f = ProjectFixture::new("alice/props").await;
            let mut objects = Objects::new();
            let commit = objects.commit_files(1, &[], "1", &[("flake.nix", "{ }")]);
            f.push(objects, vec![update("main", None, Some(&commit))])
                .await;
            let commit = hex::encode(commit);
            let id = crate::server::proposals::rows::project_id(&*f.project().await);
            let checkout = ci::export_source(&f.state, &id, &commit).await.unwrap();

            // While the job runs, its project leaves the path and another one takes it.
            if deleted {
                f.delete().await;
            } else {
                f.relocate("alice/old").await;
            }
            create_project(&f.app, f.path).await;
            let other = f.project().await;
            assert_ne!(checkout.project.id, other.id);

            let (log, published) =
                publish_bundle(&checkout.project, bundle(&store_path, &derivation)).await;
            record_published(
                (&checkout.project.storage, checkout.project.id),
                &commit,
                &manifest,
                &published,
            )
            .await
            .unwrap();
            let held = async |project: &Project| {
                let narinfo = project.storage.read_narinfo(project.id, HASH).await;
                let builds = project.storage.read_builds(project.id, &commit).await;
                (narinfo.unwrap().is_some(), builds.unwrap().len())
            };
            assert_eq!(held(&other).await, (false, 0), "{log}");
            let expected = if deleted { (false, 0) } else { (true, 1) };
            assert_eq!(held(&checkout.project).await, expected, "{log}");
            assert_eq!(log.contains("could not publish"), deleted, "{log}");

            // A later export of the same job still finds the project, unless it is gone.
            let again = ci::export_source(&f.state, &id, &commit).await;
            let found = again.ok().map(|checkout| checkout.project.id);
            assert_eq!(found, (!deleted).then_some(checkout.project.id));
        }
    }

    #[tokio::test]
    async fn a_job_finds_a_project_that_another_process_moved() {
        let f = ProjectFixture::new("alice/props").await;
        let mut objects = Objects::new();
        let commit = objects.commit_files(1, &[], "1", &[("a.txt", "a\n")]);
        f.push(objects, vec![update("main", None, Some(&commit))])
            .await;
        let id = crate::server::proposals::rows::project_id(&*f.project().await);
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

    #[test]
    fn guest_output_cannot_inject_a_build_option_or_output_selector() {
        for path in [
            "--impure",
            "/nix/store/00000000000000000000000000000000-demo.drv^*",
            "/nix/store/00000000000000000000000000000000-../demo.drv",
        ] {
            let bytes = serde_json::to_vec(&manifest(&[(BUILD_SYSTEM, "invalid", path)])).unwrap();
            assert!(parse_manifest(&bytes).is_err(), "accepted {path}");
        }
    }

    #[test]
    fn compare_populates_drv_diff_from_manifest_snapshots() {
        let old_drv = "/nix/store/11111111111111111111111111111111-app-1.0.drv";
        let new_drv = "/nix/store/22222222222222222222222222222222-app-1.1.drv";
        let old_json = serde_json::json!({
            "description": null,
            "outputs": [{"kind":"packages","system":"x86_64-linux","name":"app","derivation":old_drv,"fingerprint":null}],
            "drvs": {
                old_drv: {
                    "drv_path": old_drv,
                    "name": "app-1.0",
                    "system": "x86_64-linux",
                    "builder": "/bin/sh",
                    "args": ["-e", "build.sh"],
                    "env": {"version": "1.0"},
                    "input_drvs": {},
                    "input_srcs": []
                }
            }
        });
        let new_json = serde_json::json!({
            "description": null,
            "outputs": [{"kind":"packages","system":"x86_64-linux","name":"app","derivation":new_drv,"fingerprint":null}],
            "drvs": {
                new_drv: {
                    "drv_path": new_drv,
                    "name": "app-1.1",
                    "system": "x86_64-linux",
                    "builder": "/bin/sh",
                    "args": ["-e", "build.sh"],
                    "env": {"version": "1.1"},
                    "input_drvs": {},
                    "input_srcs": []
                }
            }
        });
        let old = parse_manifest(&serde_json::to_vec(&old_json).unwrap()).unwrap();
        let new = parse_manifest(&serde_json::to_vec(&new_json).unwrap()).unwrap();
        let changes = compare(&old, &new);
        assert_eq!(changes.len(), 1);
        let diff = changes[0].drv_diff.as_ref().expect("expected drv_diff");
        assert_eq!(diff.env_changes.len(), 1);
        assert_eq!(diff.env_changes[0].key, "version");
        assert_eq!(diff.env_changes[0].old_value.as_deref(), Some("1.0"));
        assert_eq!(diff.env_changes[0].new_value.as_deref(), Some("1.1"));

        // A job stores the changes and the Flake page reads them back.
        let stored = serde_json::to_string(&changes).unwrap();
        let read = stored_changes(&stored).unwrap();
        assert_eq!(serde_json::to_string(&read).unwrap(), stored);
        assert_eq!(read[0].drv_diff.as_ref().unwrap().env_changes.len(), 1);
        // Older jobs stored no causal chain.
        let mut old: serde_json::Value = serde_json::from_str(&stored).unwrap();
        let removed = old[0]["drvDiff"]
            .as_object_mut()
            .unwrap()
            .remove("causalChain");
        assert!(removed.is_some());
        let read = stored_changes(&old.to_string()).unwrap();
        assert_eq!(read[0].drv_diff.as_ref().unwrap().env_changes.len(), 1);
        // Older jobs stored no diffs.
        let old = r#"[{"kind":"packages","system":null,"name":"app","change":"modified"}]"#;
        let read = stored_changes(old).unwrap();
        assert!(read[0].drv_diff.is_none() && read[0].closure_diff.is_none());
    }

    fn hash_of(name: &str) -> String {
        let hash = blake3::hash(name.as_bytes()).to_hex();
        hash[..32].replace('e', "0")
    }

    fn path_of(name: &str) -> String {
        format!("/nix/store/{}-{name}", hash_of(name))
    }

    /// An export of store paths: the name, content, references and deriver of each.
    fn export(paths: &[(&str, &str, &[&str], &str)]) -> Arc<Bundle> {
        let mut nars = Vec::new();
        let mut entries = Vec::new();
        for (name, content, references, deriver) in paths {
            let nar = content.as_bytes().to_vec();
            let hash = nix_cache::nar_hash(&nar);
            entries.push(serde_json::json!({
                "nar_hash": hash, "nar_size": nar.len(), "store_path": path_of(name),
                "references": references.iter().map(|name| path_of(name)).collect::<Vec<_>>(),
                "deriver": path_of(deriver),
            }));
            nars.push((format!("nar/{hash}.nar"), nar));
        }
        let manifest = serde_json::json!({ "entries": entries }).to_string();
        nars.insert(0, ("manifest.json".to_owned(), manifest.into_bytes()));
        let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
        for (name, body) in nars {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, &body[..]).unwrap();
        }
        Arc::new(Bundle::open(tar.into_inner().unwrap()).unwrap())
    }

    /// Starts a trunk job of the commit `n`.
    async fn start_trunk(db: &DatabaseConnection, project: &Project, n: usize) -> i64 {
        let id = crate::server::proposals::rows::project_id(project);
        let row = db.query_one_raw(statement(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status)
             VALUES (?, 'trunk', ?, ?, 'running') RETURNING id",
            [
                id.as_str().into(),
                n.to_string().into(),
                format!("{n:040x}").into(),
            ],
        ));
        let row = row.await.unwrap().unwrap();
        row.try_get_by_index(0).unwrap()
    }

    /// Runs a trunk job of the commit `n`, whose flake has `packages` (name and derivation) and
    /// which built `paths`.
    async fn trunk(
        db: &DatabaseConnection,
        project: &Project,
        n: usize,
        packages: &[(&str, &str)],
        paths: &[(&str, &str, &[&str], &str)],
    ) {
        let job = start_trunk(db, project, n).await;
        let packages: Vec<(&str, String)> = packages
            .iter()
            .map(|(name, drv)| (*name, path_of(drv)))
            .collect();
        let packages: Vec<(&str, &str, &str)> = packages
            .iter()
            .map(|(name, drv)| (BUILD_SYSTEM, *name, drv.as_str()))
            .collect();
        let manifest = manifest(&packages);
        let (log, published) = publish_bundle(project, export(paths)).await;
        assert_eq!(published.len(), paths.len(), "{log}");
        record_published(
            (&project.storage, project.id),
            &format!("{n:040x}"),
            &manifest,
            &published,
        )
        .await
        .unwrap();
        db.execute_raw(statement(
            "UPDATE sandbox_jobs SET status = 'passed', manifest = ? WHERE id = ?",
            [serde_json::to_string(&manifest).unwrap().into(), job.into()],
        ))
        .await
        .unwrap();
        // Builds are ordered by milliseconds.
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    async fn is_cached(project: &Project, name: &str) -> bool {
        let hash = hash_of(name);
        let read = project.storage.read_narinfo(project.id, &hash).await;
        read.unwrap().is_some()
    }

    #[tokio::test]
    async fn cleaning_the_cache_keeps_what_trunk_still_has_however_old() {
        let f = ProjectFixture::new("alice/cache-gc").await;
        let project = f.project().await;
        let db = &f.state.db;
        let lib: &[(&str, &str, &[&str], &str)] = &[
            ("lib", "lib", &["libc"], "lib.drv"),
            ("lib-dev", "lib-dev", &["lib"], "lib.drv"),
            ("libc", "libc", &[], "libc.drv"),
        ];
        let gone: (&str, &str, &[&str], &str) = ("gone", "gone", &[], "gone.drv");
        let paths = [lib, &[gone]].concat();
        let packages = [("lib", "lib.drv"), ("gone", "gone.drv")];
        trunk(db, &project, 0, &packages, &paths).await;
        // How a source is fetched changed, which gives the same outputs from another derivation.
        let refetched = lib
            .iter()
            .map(|&(name, nar, refs, _)| (name, nar, refs, "lib2.drv"))
            .collect::<Vec<_>>();
        trunk(db, &project, 1, &[("lib", "lib2.drv")], &refetched[..2]).await;
        for n in 2..=13 {
            let (app, drv) = (format!("app-{n}"), format!("app-{n}.drv"));
            trunk(
                db,
                &project,
                n,
                &[("lib", "lib2.drv"), ("app", &drv)],
                &[(&app, &app, &["libc"], &drv)],
            )
            .await;
        }
        // The evaluation of the tip failed.
        let failed = start_trunk(db, &project, 14).await;
        let end = "UPDATE sandbox_jobs SET status = 'failed' WHERE id = ?";
        db.execute_raw(statement(end, [failed.into()]))
            .await
            .unwrap();

        // The package that trunk no longer has, and the two builds before the last ten.
        let refused = clean_binary_cache(&project, 10, 2).await.err().unwrap();
        assert_eq!(refused.code, "cache_changed");
        assert!(is_cached(&project, "gone").await);
        let cleaned = clean_binary_cache(&project, 10, 3).await.unwrap();
        assert_eq!((cleaned.removed_nars, cleaned.kept_nars), (3, 13));
        for name in ["lib", "lib-dev", "libc", "app-4", "app-13"] {
            assert!(is_cached(&project, name).await, "{name}");
        }
        for (n, name) in [(0, "gone"), (2, "app-2"), (3, "app-3")] {
            assert!(!is_cached(&project, name).await, "{name}");
            // Nothing offers a package that is gone for a release.
            let commit = format!("{n:040x}");
            let builds = project.storage.read_builds(project.id, &commit);
            let builds = builds.await.unwrap();
            assert!(builds.iter().all(|build| build.attr == "lib"), "{name}");
        }
        assert_eq!(
            clean_binary_cache(&project, 10, 0)
                .await
                .unwrap()
                .removed_nars,
            0
        );
    }

    #[tokio::test]
    async fn cleaning_the_cache_during_builds_leaves_no_record_without_its_nar() {
        let f = ProjectFixture::new("alice/cache-race").await;
        let project = f.project().await;
        let db = &f.state.db;
        trunk(db, &project, 0, &[], &[]).await;
        let running = start_trunk(db, &project, 1).await;
        let refused = clean_binary_cache(&project, 1, i64::MAX).await.err();
        assert_eq!(refused.unwrap().code, "cache_busy");
        let end = "UPDATE sandbox_jobs SET status = 'error' WHERE id = ?";
        db.execute_raw(statement(end, [running.into()]))
            .await
            .unwrap();

        let cleaner = tokio::spawn({
            let project = project.clone();
            async move {
                let mut removed = 0;
                loop {
                    match clean_binary_cache(&project, 1, i64::MAX).await {
                        Ok(cleaned) => removed += cleaned.removed_nars,
                        Err(error) => assert_eq!(error.code, "cache_busy"),
                    }
                    if is_cached(&project, "end").await {
                        return removed;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        // Two versions take turns, so each build publishes paths that a cleanup just removed or is
        // about to.
        for n in 2..=25 {
            let app = format!("app-{}", n % 2);
            let (dev, dep, drv) = (
                format!("{app}-dev"),
                format!("{app}-dep"),
                format!("{app}.drv"),
            );
            let paths: [(&str, &str, &[&str], &str); 3] = [
                (&dep, &dep, &[], "dep.drv"),
                (&app, &app, &[&dep], &drv),
                (&dev, &dev, &[&app], &drv),
            ];
            trunk(db, &project, n, &[("app", &drv)], &paths).await;
            // Whatever the job recorded is there, and so is all that belongs to it.
            for name in [&app, &dev, &dep] {
                assert!(is_cached(&project, name).await, "{n}: {name}");
            }
        }
        trunk(db, &project, 26, &[], &[("end", "end", &[], "end.drv")]).await;
        assert!(cleaner.await.unwrap() > 0);
        let dangling = db.query_one_raw(statement(
            "SELECT COUNT(*) FROM shelter_builds b WHERE NOT EXISTS (
                 SELECT 1 FROM shelter_nars n WHERE n.project_id = b.project_id
                 AND n.path_hash = substr(b.store_path, 12, 32) AND n.nar_hash = b.nar_hash)",
            [],
        ));
        let dangling: i64 = dangling
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(dangling, 0);
        for (_, narinfo) in project.storage.read_all_narinfos(project.id).await.unwrap() {
            let hash = narinfo.split("NarHash: sha256:").nth(1).unwrap();
            let hash = hash.lines().next().unwrap();
            let nar = project.storage.read_nar(project.id, hash, None).await;
            assert!(nar.unwrap().is_some(), "{narinfo}");
        }
    }

    #[tokio::test]
    async fn a_package_is_in_the_cache_only_with_all_its_outputs() {
        let f = ProjectFixture::new("alice/outputs").await;
        let project = f.project().await;
        let (app, lib) = (path_of("app.drv"), path_of("lib.drv"));
        let mut flake = manifest(&[(BUILD_SYSTEM, "app", &app), (BUILD_SYSTEM, "lib", &lib)]);
        let outputs = |names: &[(&str, &str)]| {
            let paths = names
                .iter()
                .map(|(name, path)| ((*name).to_owned(), Some(path_of(path))));
            paths.collect::<BTreeMap<_, _>>()
        };
        flake.drv_outputs = BTreeMap::from([
            (app.clone(), outputs(&[("out", "app")])),
            (lib.clone(), outputs(&[("dev", "lib-dev"), ("out", "lib")])),
        ]);
        let flake = parse_manifest(&serde_json::to_vec(&flake).unwrap()).unwrap();
        let job = Job {
            id: 1,
            project_id: crate::server::proposals::rows::project_id(&project),
            kind: JobKind::Trunk,
            commit_id: "01".into(),
            before_commit: None,
            proposal_id: None,
            proposal_number: None,
            target_system: BUILD_SYSTEM.into(),
            bookmark: None,
            effect_name: None,
            attempt: 1,
            earlier_attempts: 0,
        };
        let missing = async || {
            missing_from_cache(
                &f.state,
                (&project.storage, project.id),
                (&job).into(),
                &flake,
            )
            .await
            .unwrap()
        };
        let built = async || {
            let builds = project.storage.read_builds(project.id, "01").await.unwrap();
            let names = builds.into_iter().map(|build| build.attr);
            names.collect::<Vec<_>>()
        };
        assert_eq!(missing().await.len(), 2);
        // Only the export of `app` worked. It needs an output of `lib`.
        let paths: [(&str, &str, &[&str], &str); 2] = [
            ("app", "app", &["lib-dev"], "app.drv"),
            ("lib-dev", "lib-dev", &[], "lib.drv"),
        ];
        let (_, published) = publish_bundle(&project, export(&paths)).await;
        record_exports(
            (&project.storage, project.id),
            "01",
            &flake,
            &[],
            &published,
        )
        .await
        .unwrap();
        assert_eq!(built().await, ["app"], "`dev` is not the package");
        assert_eq!(missing().await, [lib.clone()]);

        // A job that was interrupted left no record of what it added. The cache has all of `lib` only
        // after this.
        let forget = async || {
            let sql = "DELETE FROM shelter_exports";
            f.state.db.execute_unprepared(sql).await.unwrap();
        };
        forget().await;
        assert_eq!(missing().await, [lib.clone()]);
        let paths: [(&str, &str, &[&str], &str); 2] = [
            ("lib", "lib", &["libc"], "lib.drv"),
            ("libc", "libc", &[], "libc.drv"),
        ];
        publish_bundle(&project, export(&paths)).await;
        forget().await;
        project
            .storage
            .start_export(project.id, &lib, 1)
            .await
            .unwrap();
        assert!(missing().await.is_empty());
        // It is a build of the commit all the same, for a release to have.
        assert_eq!(built().await, ["app", "lib"]);
        // The job of an older commit fails to add it, and comes last.
        let late = BTreeMap::from([(&*lib, "no")]);
        project
            .storage
            .record_exports(project.id, &BTreeSet::new(), &late, 2)
            .await
            .unwrap();
        assert!(missing().await.is_empty());
        // But not without what it needs at run time.
        forget().await;
        let sql = format!(
            "DELETE FROM shelter_nars WHERE path_hash = '{}'",
            hash_of("libc")
        );
        f.state.db.execute_unprepared(&sql).await.unwrap();
        assert_eq!(missing().await, [lib.clone()]);

        // What fails, or takes its job down, goes behind the others.
        project
            .storage
            .record_exports(
                project.id,
                &BTreeSet::new(),
                &BTreeMap::from([(&*lib, "no")]),
                1,
            )
            .await
            .unwrap();
        let sql = "UPDATE shelter_exports SET published = 0; DELETE FROM shelter_nars";
        f.state.db.execute_unprepared(sql).await.unwrap();
        assert_eq!(missing().await, [app.clone(), lib.clone()]);
        let sql = "UPDATE shelter_exports SET tries = 0, tried_at = 0";
        f.state.db.execute_unprepared(sql).await.unwrap();
        let first = missing().await.remove(0);
        project
            .storage
            .start_export(project.id, &first, 2)
            .await
            .unwrap();
        assert_eq!(missing().await[1], first);
    }

    /// A path that doesn't build the same twice, on two runners.
    #[tokio::test]
    async fn a_build_is_recorded_with_the_nar_that_the_cache_serves() {
        let f = ProjectFixture::new("alice/twice").await;
        let project = f.project().await;
        let db = &f.state.db;
        for (n, content) in ["first", "the second"].into_iter().enumerate() {
            let paths: [(&str, &str, &[&str], &str); 1] = [("app", content, &[], "app.drv")];
            trunk(db, &project, n, &[("app", "app.drv")], &paths).await;
            let commit = format!("{n:040x}");
            let builds = project.storage.read_builds(project.id, &commit);
            let build = builds.await.unwrap().pop().unwrap();
            assert_eq!(build.nar_hash, nix_cache::nar_hash(b"first"));
            assert_eq!(build.nar_size, 5);
            assert_eq!(
                build.nar_sha256,
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest("first"))
            );
            let nar = project.storage.read_nar(project.id, &build.nar_hash, None);
            assert!(nar.await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn closures_are_kept_for_a_limited_number_of_builds() {
        let f = ProjectFixture::new("alice/closures").await;
        let project = f.project().await;
        // Trunk built the package once, then proposals did, very often.
        start_trunk(&f.state.db, &project, 0).await;
        let snapshot = [("app".to_owned(), BUILD_SYSTEM.to_owned(), "{}".to_owned())];
        let limit = crate::server::storage::MAX_CLOSURE_SNAPSHOTS;
        for n in 0..=limit + 1 {
            project
                .storage
                .record_closure_snapshots(project.id, &format!("{n:040x}"), &snapshot, n)
                .await
                .unwrap();
        }
        let kept = async |n: i64| {
            let commit = format!("{n:040x}");
            let read = project.storage.read_closure_snapshots(project.id, &commit);
            !read.await.unwrap().is_empty()
        };
        assert_eq!(
            [
                kept(0).await,
                kept(1).await,
                kept(2).await,
                kept(limit + 1).await
            ],
            [true, false, true, true]
        );
        // Outputs under ever new names are limited too, but not what trunk has.
        let manifest = manifest(&[(BUILD_SYSTEM, "app", &path_of("app.drv"))]);
        f.state
            .db
            .execute_raw(statement(
                "UPDATE sandbox_jobs SET manifest = ?",
                [serde_json::to_string(&manifest).unwrap().into()],
            ))
            .await
            .unwrap();
        let many = crate::server::storage::MAX_PROJECT_CLOSURE_SNAPSHOTS;
        let names: Vec<_> = (0..=many)
            .map(|n| {
                (
                    format!("name-{n}"),
                    BUILD_SYSTEM.to_owned(),
                    "{}".to_owned(),
                )
            })
            .collect();
        project
            .storage
            .record_closure_snapshots(project.id, "ff", &names, 10 * many)
            .await
            .unwrap();
        let rows = statement("SELECT count(*) FROM shelter_closure_snapshots", []);
        let rows = f.state.db.query_one_raw(rows).await.unwrap().unwrap();
        assert_eq!(rows.try_get_by_index::<i64>(0).unwrap(), many + 1);
        assert!(kept(0).await && !kept(limit).await);
        let trunk = project
            .storage
            .closure_commits(project.id, BUILD_SYSTEM, "app", 8);
        assert_eq!(trunk.await.unwrap(), [format!("{:040x}", 0)]);
    }

    #[test]
    fn outputs_with_the_same_derivation_share_one_diff() {
        let snapshot = |drv: &str| DrvSnapshot {
            drv_path: drv.to_owned(),
            env: (0..64).map(|n| (n.to_string(), drv.repeat(8))).collect(),
            ..Default::default()
        };
        let flake = |version: &str, derivations: usize| {
            let mut result = Manifest::default();
            for at in 0..1024 {
                let drv = path_of(&format!("{version}-{}.drv", at % derivations));
                let outputs = manifest(&[(BUILD_SYSTEM, &format!("app{at:04}"), &drv)]).outputs;
                result.outputs.extend(outputs);
                result.drvs.insert(drv.clone(), snapshot(&drv));
            }
            result
        };
        let changes = compare(&flake("old", 1), &flake("new", 1));
        assert_eq!(changes.len(), 1024);
        assert!(changes[0].drv_diff.is_some() && changes[0].drv_diff_note.is_none());
        for change in &changes[1..] {
            assert!(change.drv_diff.is_none());
            let note = change.drv_diff_note.as_deref().unwrap();
            assert!(note.contains("packages.x86_64-linux.app0000"), "{note}");
        }
        // Too many different ones.
        let changes = compare(&flake("old", 1024), &flake("new", 1024));
        let shown = changes.iter().filter(|change| change.drv_diff.is_some());
        assert!((1..1024).contains(&shown.count()));
        let stored = serde_json::to_string(&changes).unwrap();
        assert!(stored.len() < 2 * MAX_DRV_DIFF_BYTES, "{}", stored.len());
        assert_eq!(stored_changes(&stored).unwrap().len(), 1024);
    }

    #[tokio::test]
    async fn this_server_takes_the_jobs_of_its_own_system_and_no_job_that_crashed_it_twice() {
        let f = crate::tests::fixture::ProjectFixture::new("alice/local").await;
        let project = crate::server::proposals::rows::project_id(&*f.project().await);
        let db = &f.state.db;
        queue_trunk(db, &project, 1, None, "00", true)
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
        let project_id = crate::server::proposals::rows::project_id(&*f.project().await);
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
