//! Durable jobs for exact published refs and on-demand Flake page evaluation.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::sea_query::StringLen;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, SqliteTransactionMode,
    TransactionOptions, TransactionTrait as _,
};
use treat::extract::Extract;

use super::ci::guest::{self, PreparedGuest};
use super::ci::{self, CacheAccess, CheckStatus, Runner};
use super::ci_graph::BuildGraph;
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_diff::{self, LockFileDiff};
use crate::server::nix_cache::{self, Bundle};
use crate::server::nix_diff::{
    ClosureDiff, ClosureSnapshot, ClosureSnapshotView, OutputClosureDiff,
};
use crate::server::nix_drv_diff::{DrvDiff, DrvSnapshot};
use crate::server::nix_nixos_diff::{NixosHostDiff, NixosSummary};
use crate::server::nix_store;
use crate::server::project::Project;
use crate::server::query::statement;
use crate::server::reads::project_path;
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::{BuildArtifact, ProjectPath, now_millis};
use crate::server::subprojects::is_wiki;
use crate::server::typeid::{ProjectId, ProposalId};

/// The flake output kind CI builds.
const PACKAGES: &str = "packages";
/// Default devShell kind cached automatically on trunk when `projects.cache_dev_shells` is enabled.
const DEV_SHELLS: &str = "devShells";
/// Default system key (used for backwards-compatible `job_key` formatting).
const BUILD_SYSTEM: &str = "x86_64-linux";
const MAX_OUTPUTS: usize = 1024;

/// Native Nix system of this server's in-process runner.
fn local_system() -> &'static str {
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

const SANDBOX_JOBS_DDL: &str = "CREATE TABLE IF NOT EXISTS sandbox_jobs (
     id INTEGER PRIMARY KEY,
     project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
     kind TEXT NOT NULL CHECK (kind IN ('trunk', 'proposal', 'eval', 'effect', 'scratch', 'reproducibility')),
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
     required_labels TEXT NOT NULL DEFAULT '[]',
     runner_id TEXT,
     lease_token_hash TEXT,
     lease_expires_at INTEGER,
     attempt INTEGER NOT NULL DEFAULT 0,
     bookmark TEXT,
     effect_name TEXT,
     no_supersede INTEGER NOT NULL DEFAULT 0,
     result_json TEXT,
     effect_cert_issued_attempt INTEGER,
     UNIQUE (project_id, kind, job_key)
 )";

pub(super) async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(SANDBOX_JOBS_DDL, [])).await?;

    // Upgrade older databases whose `sandbox_jobs` table has narrower CHECK constraints on `kind`
    // or `status` via an idempotent table rebuild.
    let existing_sql: Option<String> = db
        .query_one_raw(statement(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'sandbox_jobs'",
            [],
        ))
        .await?
        .and_then(|row| row.try_get_by_index(0).ok());

    let needs_rebuild = existing_sql
        .as_deref()
        .is_some_and(|sql| !sql.contains("'effect'") || !sql.contains("'superseded'"));

    if needs_rebuild {
        #[derive(FromQueryResult)]
        struct Col {
            name: String,
        }
        let cols: HashSet<String> = Col::find_by_statement(statement(
            "SELECT name FROM pragma_table_info('sandbox_jobs')",
            [],
        ))
        .all(db)
        .await?
        .into_iter()
        .map(|c| c.name)
        .collect();

        let sel = |col: &str, default_expr: &str| -> String {
            if cols.contains(col) {
                col.to_owned()
            } else {
                default_expr.to_owned()
            }
        };

        let copy_sql = format!(
            "INSERT INTO sandbox_jobs_v2 (
                 id, project_id, kind, job_key, commit_id, before_commit, proposal_id,
                 proposal_number, status, manifest, changes, log, image_id, build_graph,
                 eval_stats, target_system, required_labels, runner_id, lease_token_hash,
                 lease_expires_at, attempt, bookmark, effect_name, no_supersede, result_json,
                 effect_cert_issued_attempt
             )
             SELECT
                 id, project_id, kind, job_key, commit_id, before_commit, proposal_id,
                 proposal_number, status, manifest, changes, log, {}, {},
                 {}, {}, {}, {}, {},
                 {}, {}, {}, {}, {}, {},
                 {}
             FROM sandbox_jobs",
            sel("image_id", "NULL"),
            sel("build_graph", "NULL"),
            sel("eval_stats", "NULL"),
            sel("target_system", "'x86_64-linux'"),
            sel("required_labels", "'[]'"),
            sel("runner_id", "NULL"),
            sel("lease_token_hash", "NULL"),
            sel("lease_expires_at", "NULL"),
            sel("attempt", "0"),
            sel("bookmark", "NULL"),
            sel("effect_name", "NULL"),
            sel("no_supersede", "0"),
            sel("result_json", "NULL"),
            sel("effect_cert_issued_attempt", "NULL"),
        );

        let create_v2 = SANDBOX_JOBS_DDL.replace(
            "CREATE TABLE IF NOT EXISTS sandbox_jobs",
            "CREATE TABLE sandbox_jobs_v2",
        );

        let txn = db
            .begin_with_options(TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..Default::default()
            })
            .await?;
        txn.execute_raw(statement("DROP TABLE IF EXISTS sandbox_jobs_v2", []))
            .await?;
        txn.execute_raw(statement(&create_v2, [])).await?;
        txn.execute_raw(statement(&copy_sql, [])).await?;
        txn.execute_raw(statement("DROP TABLE sandbox_jobs", []))
            .await?;
        txn.execute_raw(statement(
            "ALTER TABLE sandbox_jobs_v2 RENAME TO sandbox_jobs",
            [],
        ))
        .await?;
        txn.commit().await?;
    } else {
        ci::add_missing_columns(
            db,
            "sandbox_jobs",
            &[
                "image_id",
                "build_graph",
                "eval_stats",
                "bookmark",
                "effect_name",
                "result_json",
            ],
        )
        .await?;
        #[derive(FromQueryResult)]
        struct Col {
            name: String,
        }
        let present: HashSet<String> = Col::find_by_statement(statement(
            "SELECT name FROM pragma_table_info('sandbox_jobs')",
            [],
        ))
        .all(db)
        .await?
        .into_iter()
        .map(|c| c.name)
        .collect();
        for (col, ddl) in [
            ("no_supersede", "INTEGER NOT NULL DEFAULT 0"),
            ("effect_cert_issued_attempt", "INTEGER"),
        ] {
            if !present.contains(col) {
                db.execute_raw(statement(
                    &format!("ALTER TABLE sandbox_jobs ADD COLUMN {col} {ddl}"),
                    [],
                ))
                .await?;
            }
        }
    }

    for index in [
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_queued ON sandbox_jobs (kind, id) WHERE status = 'queued'",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_commit ON sandbox_jobs (project_id, commit_id, kind, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_proposal ON sandbox_jobs (proposal_id, commit_id, id)",
        "CREATE INDEX IF NOT EXISTS sandbox_jobs_bookmark ON sandbox_jobs (project_id, bookmark, kind, status, id)",
    ] {
        db.execute_raw(statement(index, [])).await?;
    }
    Ok(())
}

pub(super) async fn recover(db: &DatabaseConnection) -> Result<(), DbErr> {
    // Non-idempotent effects must never be automatically retried after a crash/restart.
    db.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'error',
             log = COALESCE(log, '') || '\nInterrupted by server restart; effects are not automatically retried.'
         WHERE status = 'running' AND kind = 'effect'",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "UPDATE sandbox_jobs SET status = 'queued' WHERE status = 'running' AND kind <> 'effect'",
        [],
    ))
    .await?;
    Ok(())
}

pub(crate) async fn queue_trunk(
    tx: &impl ConnectionTrait,
    project: &ProjectId,
    seq: u64,
    before: Option<&str>,
    after: &str,
) -> Result<(), DbErr> {
    let systems = super::ci_runners::eligible_systems_conn(tx, project, true).await?;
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
    let systems = super::ci_runners::eligible_systems_conn(tx, project, true).await?;
    for system in systems {
        let job_key = if system == BUILD_SYSTEM {
            format!("{proposal}:{version}")
        } else {
            format!("{proposal}:{version}:{system}")
        };
        tx.execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, proposal_id, proposal_number, commit_id, before_commit, target_system)
             VALUES (?, 'proposal', ?, ?, ?, ?, ?, ?) ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project.to_string().into(),
                job_key.into(),
                proposal.to_string().into(),
                number.into(),
                commit.into(),
                base.into(),
                system.into(),
            ],
        ))
        .await?;
    }
    queue_evaluation(tx, project, commit, Some(number), local).await?;
    Ok(())
}

/// Queues an evaluation of `commit`, unless a job has evaluated it or will. Returns whether it did.
///
/// `proposal` is the number of the proposal whose tip it is, or `None` for a page visit. Page visits
/// run first, and only they are refused when the queue is full. The row's `proposal_id` stays empty:
/// it marks the jobs that run a proposal's checks.
async fn queue_evaluation(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    commit: &str,
    proposal: Option<i32>,
    local: bool,
) -> Result<bool, DbErr> {
    let systems = super::ci_runners::eligible_systems_conn(db, project, local).await?;
    let target_system = systems
        .iter()
        .find(|s| s.as_str() == BUILD_SYSTEM)
        .or_else(|| systems.first())
        .map_or(BUILD_SYSTEM, String::as_str);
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
    /// Bounded semantic NixOS summaries keyed by `nixosConfigurations.<host>` name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) nixos_summaries: BTreeMap<String, NixosSummary>,
    /// Stored in `sandbox_jobs.eval_stats`, not in the manifest. `None` for a partial evaluation: it
    /// did less work, which would look like an improvement.
    #[serde(skip)]
    stats: Option<EvalStats>,
}

impl Manifest {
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
            nixos_summaries,
            stats,
        }
    }
}

/// Reads `sandbox_jobs.changes`: [`FlakeChange`]s, of which older jobs stored fewer fields.
fn stored_changes(json: &str) -> Result<Vec<FlakeChange>, serde_json::Error> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct StoredChange {
        kind: String,
        system: Option<String>,
        name: String,
        change: Change,
        #[serde(default)]
        drv_diff: Option<DrvDiff>,
    }
    let changes: Vec<StoredChange> = serde_json::from_str(json)?;
    Ok(changes
        .into_iter()
        .map(|item| FlakeChange {
            kind: item.kind,
            system: item.system,
            name: item.name,
            change: item.change,
            closure_diff: None,
            drv_diff: item.drv_diff,
        })
        .collect())
}

pub(super) fn decode_stored_manifest(json: &str) -> Result<Manifest, serde_json::Error> {
    serde_json::from_str::<RawManifest>(json).map(Manifest::from)
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct SystemRunStatus {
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
    project_id: String,
    commit: String,
    id: CommitId,
}

impl Revision {
    async fn resolve(state: &AppState, path: &str, commit: String) -> ApiResult<Self> {
        let path = project_path(path)?;
        let project = state.registry.get(&path).await?;
        let project_id = crate::server::proposals::rows::project_id(&project).to_string();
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

    async fn recorded(&self, state: &AppState) -> ApiResult<Option<FlakeEvaluation>> {
        let Some(row) = StoredEvaluation::find_by_statement(statement(
            "SELECT status, before_commit, manifest, changes, log, build_graph FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ?
             AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ? OR status = 'passed')))
             ORDER BY CASE kind WHEN 'trunk' THEN 0 ELSE 1 END, id DESC LIMIT 1",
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
        let has_remote = if let Ok(pid) = ProjectId::parse(&self.project_id) {
            super::ci_runners::has_enabled_runner(&state.db, Some(&pid)).await?
        } else {
            false
        };
        if state.ci.is_none()
            && !has_remote
            && matches!(row.status, CheckStatus::Queued | CheckStatus::Running)
        {
            return Ok(Some(FlakeEvaluation::empty(
                EvaluationStatus::Disabled,
                None,
            )));
        }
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
            .map(stored_changes)
            .transpose()
            .map_err(invalid)?;
        let project = state.registry.get(&self.path).await.ok();
        let new_snaps = match &project {
            Some(project) => project
                .storage
                .read_closure_snapshots(project.id, &self.commit)
                .await
                .unwrap_or_default(),
            None => std::collections::BTreeMap::new(),
        };
        if let Some(project) = &project {
            let builds = project
                .storage
                .read_builds(project.id, &self.commit)
                .await
                .unwrap_or_default();
            for output in &mut manifest.outputs {
                if output.kind != PACKAGES && output.kind != DEV_SHELLS {
                    continue;
                }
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
                if let Some(snap_json) = new_snaps
                    .get(&snap_key)
                    .or_else(|| new_snaps.get(&(system.to_owned(), output.name.clone())))
                    && let Ok(snap) = ClosureSnapshot::parse(snap_json)
                {
                    let view = snap.to_view();
                    output.closure_size = Some(view.total_size);
                    output.closure_paths = Some(view.path_count);
                }
            }
        }
        if let (Some(before), Some(list), Some(project)) =
            (row.before_commit.as_deref(), changes.as_mut(), &project)
        {
            let old_snaps = project
                .storage
                .read_closure_snapshots(project.id, before)
                .await
                .unwrap_or_default();
            for change in list.iter_mut() {
                if change.kind != PACKAGES || change.change != Change::Modified {
                    continue;
                }
                let Some(system) = change.system.as_deref() else {
                    continue;
                };
                let key = (system.to_owned(), change.name.clone());
                if let (Some(old_json), Some(new_json)) = (old_snaps.get(&key), new_snaps.get(&key))
                    && let (Ok(old_snap), Ok(new_snap)) = (
                        ClosureSnapshot::parse(old_json),
                        ClosureSnapshot::parse(new_json),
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
        #[derive(FromQueryResult)]
        struct SysRunRow {
            target_system: String,
            status: CheckStatus,
            runner_name: Option<String>,
        }
        let sys_rows = SysRunRow::find_by_statement(statement(
            "SELECT j.target_system, j.status,
                    COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' THEN 'local' ELSE NULL END) AS runner_name
             FROM sandbox_jobs j
             LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.project_id = ? AND j.commit_id = ? AND j.kind IN ('trunk', 'eval')
             ORDER BY j.kind DESC, j.id DESC",
            [self.project_id.as_str().into(), self.commit.as_str().into()],
        ))
        .all(&state.db)
        .await
        .unwrap_or_default();
        let mut seen_systems = HashSet::new();
        let mut system_runs = Vec::new();
        for r in sys_rows {
            if seen_systems.insert(r.target_system.clone()) {
                system_runs.push(SystemRunStatus {
                    system: r.target_system,
                    status: r.status.into(),
                    runner_name: r.runner_name,
                });
            }
        }
        system_runs.sort_by(|a, b| a.system.cmp(&b.system));
        Ok(Some(FlakeEvaluation {
            status: row.status.into(),
            eval_status: manifest.eval_status,
            description: manifest.description,
            outputs: manifest.outputs,
            changes,
            log: row.log,
            graph,
            system_runs,
        }))
    }
}

/// Closure diffs for every package output built at both `from` and `to` (REST & RPC helper).
pub async fn compare_closures(
    state: &AppState,
    path: &ProjectPath,
    from: &str,
    to: &str,
) -> ApiResult<Vec<OutputClosureDiff>> {
    let snapshot = state.registry.snapshot(path).await?;
    let from_id = snapshot.resolve(from).await?;
    let to_id = snapshot.resolve(to).await?;
    let project = snapshot.project();
    let old_snaps = project
        .storage
        .read_closure_snapshots(project.id, &from_id.hex())
        .await?;
    let new_snaps = project
        .storage
        .read_closure_snapshots(project.id, &to_id.hex())
        .await?;
    let mut diffs = Vec::new();
    for ((system, attr), new_json) in new_snaps {
        let Some(old_json) = old_snaps.get(&(system.clone(), attr.clone())) else {
            continue;
        };
        if let (Ok(old_snap), Ok(new_snap)) = (
            ClosureSnapshot::parse(old_json),
            ClosureSnapshot::parse(&new_json),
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
    let Some(old_json) = project
        .storage
        .read_closure_snapshot(project.id, &from_commit, &system, &attr)
        .await?
    else {
        return Ok(None);
    };
    let Some(new_json) = project
        .storage
        .read_closure_snapshot(project.id, &to_commit, &system, &attr)
        .await?
    else {
        return Ok(None);
    };
    let Ok(old_snap) = ClosureSnapshot::parse(&old_json) else {
        return Ok(None);
    };
    let Ok(new_snap) = ClosureSnapshot::parse(&new_json) else {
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

/// Combined Nix impact of a proposal commit against the project's default bookmark (`trunk()`):
/// lockfile changes, evaluated output changes, evaluation cost, and runtime closure deltas.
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
    /// Newly added/removed CVEs per changed output (head minus base, with repo TOML whitelist).
    pub cve_diffs: Vec<crate::server::ci_cve::OutputCveDiff>,
    /// Semantic NixOS system diffs (systemd units, firewall ports, `/etc`, packages, kernel).
    pub nixos_diffs: Vec<NixosHostDiff>,
    /// Whether an evaluation of the commit is queued or running, so asking again will show more.
    pub evaluating: bool,
}

/// Computes the Nix impact (lockfile diffs, evaluated output changes, and closure deltas) of
/// `commit` against `trunk()` without booting a VM.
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
    let base_id = snapshot.resolve("trunk()").await.ok();
    let base_hex = base_id.as_ref().map(|id| id.hex());

    let read_text = async |id: &CommitId, name: &str| -> Option<String> {
        let rp = RepoPathBuf::from_internal_string(name).ok()?;
        match snapshot.read_path(id, &rp, Some(256 << 10)).await.ok()? {
            PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
                crate::server::repo::files::text(&file.bytes).map(str::to_owned)
            }
            _ => None,
        }
    };

    let head_flake = read_text(&head_id, "flake.lock").await;
    let head_tack = read_text(&head_id, ".tack/pins.lock.json").await;
    let head_tack_toml = read_text(&head_id, ".tack/pins.toml").await;
    let base_flake = match &base_id {
        Some(id) => read_text(id, "flake.lock").await,
        None => None,
    };
    let base_tack = match &base_id {
        Some(id) => read_text(id, ".tack/pins.lock.json").await,
        None => None,
    };
    let has_nix = head_flake.is_some()
        || head_tack.is_some()
        || head_tack_toml.is_some()
        || base_flake.is_some()
        || base_tack.is_some()
        || has_evaluable_nix(&snapshot, &head_id)
            .await
            .unwrap_or(false);

    let origin = &state.auth_runtime.origin;
    let mut lock_diffs = Vec::new();
    if base_flake != head_flake
        && let Some(diff) =
            lock_diff::diff_flake_lock(base_flake.as_deref(), head_flake.as_deref(), origin)
    {
        lock_diffs.push(diff);
    }
    if base_tack != head_tack
        && let Some(diff) = lock_diff::diff_tack_lock(
            base_tack.as_deref(),
            head_tack.as_deref(),
            head_tack_toml.as_deref(),
            origin,
        )
    {
        lock_diffs.push(diff);
    }

    let project = snapshot.project();
    let project_type_id = crate::server::proposals::rows::project_id(project).to_string();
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

    // Enrich each modified derivation's causal chain with changed repo files & bumped lock inputs.
    if let Some(changes) = output_changes.as_mut()
        && changes.iter().any(|c| c.drv_diff.is_some())
    {
        let bumped_inputs: Vec<String> = lock_diffs
            .iter()
            .flat_map(|ld| ld.entries.iter().map(|e| e.name.clone()))
            .collect();
        let changed_files: Vec<String> = match base_hex.as_deref() {
            Some(base) => crate::server::reads::compare(state, &path, base, &head_hex)
                .await
                .map(|diff| diff.files.into_iter().map(|f| f.path).take(64).collect())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        for change in changes.iter_mut() {
            if let Some(drv_diff) = change.drv_diff.as_mut() {
                drv_diff.enrich_causal_chain(&changed_files, &bumped_inputs);
            }
        }
    }

    let mut cve_diffs = Vec::new();
    if let Some(base) = base_hex.as_deref() {
        let old_snaps = project
            .storage
            .read_closure_snapshots(project.id, base)
            .await
            .unwrap_or_default();
        let new_snaps = project
            .storage
            .read_closure_snapshots(project.id, &head_hex)
            .await
            .unwrap_or_default();
        if let Some(changes) = output_changes.as_mut() {
            for change in changes.iter_mut() {
                if change.kind != PACKAGES || change.change != Change::Modified {
                    continue;
                }
                let Some(system) = change.system.as_deref() else {
                    continue;
                };
                let key = (system.to_owned(), change.name.clone());
                if let (Some(old_json), Some(new_json)) = (old_snaps.get(&key), new_snaps.get(&key))
                    && let (Ok(old_snap), Ok(new_snap)) = (
                        ClosureSnapshot::parse(old_json),
                        ClosureSnapshot::parse(new_json),
                    )
                {
                    change.closure_diff = Some(ClosureDiff::between(&old_snap, &new_snap));
                }
            }
        }
        let pid = crate::server::proposals::rows::project_id(project);
        cve_diffs = crate::server::ci_cve::compute_proposal_cve_diffs(
            state, &path, &pid, base, &head_hex, &old_snaps, &new_snaps,
        )
        .await;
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
        && (state.ci.is_some()
            || super::ci_runners::has_enabled_runner(
                &state.db,
                Some(&crate::server::proposals::rows::project_id(project)),
            )
            .await?);

    Ok(ProposalNixImpact {
        base_commit: base_hex,
        head_commit: head_hex,
        has_nix,
        lock_diffs,
        output_changes,
        nixos_diffs,
        head_eval_errors,
        eval_cost,
        cve_diffs,
        evaluating,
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
    let project_type_id = crate::server::proposals::rows::project_id(&project).to_string();
    let limit = limit.unwrap_or(12).clamp(1, 20);

    #[derive(FromQueryResult)]
    struct HistoryRow {
        commit_id: String,
        status: CheckStatus,
        manifest: Option<String>,
    }

    let rows = HistoryRow::find_by_statement(statement(
        "SELECT commit_id, status, manifest FROM sandbox_jobs
         WHERE project_id = ? AND kind = 'trunk' AND status NOT IN ('queued', 'running')
         ORDER BY id DESC LIMIT ?",
        [project_type_id.as_str().into(), (limit * 2).into()],
    ))
    .all(&state.db)
    .await?;

    let eligible_systems: HashSet<String> = super::ci_runners::eligible_systems(
        &state.db,
        &crate::server::proposals::rows::project_id(&project),
        true,
    )
    .await
    .unwrap_or_else(|_| vec![local_system().to_owned()])
    .into_iter()
    .collect();

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        if !seen.insert(row.commit_id.clone()) {
            continue;
        }
        let manifest = row
            .manifest
            .as_deref()
            .and_then(|json| decode_stored_manifest(json).ok())
            .unwrap_or_default();
        let outputs = manifest
            .outputs
            .into_iter()
            .filter(|o| {
                o.system
                    .as_deref()
                    .is_none_or(|s| eligible_systems.contains(s))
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
        });
        if entries.len() >= usize::try_from(limit).unwrap_or(12) {
            break;
        }
    }
    Ok(entries)
}

#[treat::schema]
pub struct BinaryCacheGcStatus {
    pub reclaimable_nars: i64,
    pub protected_nars: i64,
    pub protected_commits: i64,
    pub can_maintain: bool,
}

#[treat::schema]
pub struct BinaryCacheGcResult {
    pub removed_nars: i64,
    pub kept_nars: i64,
}

async fn protected_cache_commits(
    state: &AppState,
    project: &Project,
    keep_trunk_builds: i64,
) -> ApiResult<HashSet<String>> {
    let mut keep = HashSet::new();
    let project_type_id = crate::server::proposals::rows::project_id(project).to_string();
    let release_rows = state
        .db
        .query_all_raw(statement(
            "SELECT commit_id FROM releases WHERE project_id = ? AND commit_id IS NOT NULL",
            [project_type_id.as_str().into()],
        ))
        .await?;
    for row in release_rows {
        if let Ok(commit) = row.try_get_by_index::<String>(0) {
            keep.insert(commit);
        }
    }
    let recent = project
        .storage
        .recent_build_commits(project.id, keep_trunk_builds.clamp(1, 100))
        .await?;
    keep.extend(recent);
    Ok(keep)
}

/// Previews binary-cache garbage collection (NARs unreachable from published releases + latest N
/// trunk builds).
#[treat::rpc(browser)]
pub async fn binary_cache_gc_preview(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: Option<i64>,
) -> ApiResult<BinaryCacheGcStatus> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = crate::server::proposals::rows::project_id(&project);
    let can_maintain =
        crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await?;
    let keep = protected_cache_commits(state, &project, keep_trunk_builds.unwrap_or(10)).await?;
    let (reclaimable_nars, protected_nars) = project
        .storage
        .preview_binary_cache_gc(project.id, &keep)
        .await?;
    Ok(BinaryCacheGcStatus {
        reclaimable_nars,
        protected_nars,
        protected_commits: i64::try_from(keep.len()).unwrap_or(i64::MAX),
        can_maintain,
    })
}

/// Runs binary-cache garbage collection for a project (maintainers only), preserving every NAR
/// reachable from published releases and the latest `keep_trunk_builds` trunk commits.
#[treat::rpc(browser)]
pub async fn run_binary_cache_gc(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: Option<i64>,
) -> ApiResult<BinaryCacheGcResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = crate::server::proposals::rows::project_id(&project);
    if !crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run binary cache garbage collection.",
        ));
    }
    let keep = protected_cache_commits(state, &project, keep_trunk_builds.unwrap_or(10)).await?;
    let (removed_nars, kept_nars) = project.storage.gc_binary_cache(project.id, &keep).await?;
    Ok(BinaryCacheGcResult {
        removed_nars,
        kept_nars,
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
    flake_evaluation_inner(state, &viewer.user().id, &path, &commit).await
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
        .recorded(state)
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
    access::project_path(state, &viewer.user().id, &path).await?;
    let revision = Revision::resolve(state, &path, commit).await?;
    if let Some(evaluation) = revision.recorded(state).await? {
        return Ok(evaluation);
    }
    if is_wiki(revision.path.as_str()) {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some("The flake of a wiki is not evaluated.".into()),
        ));
    }
    let project_id = ProjectId::parse(&revision.project_id)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let has_remote = super::ci_runners::has_enabled_runner(&state.db, Some(&project_id)).await?;
    if state.ci.is_none() && !has_remote {
        return Ok(FlakeEvaluation::empty(EvaluationStatus::Disabled, None));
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
    if !queued && revision.recorded(state).await?.is_none() {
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
enum JobKind {
    Trunk,
    Proposal,
    Eval,
    Scratch,
    Reproducibility,
}

#[derive(FromQueryResult)]
struct Job {
    id: i64,
    project_id: ProjectId,
    kind: JobKind,
    commit_id: String,
    before_commit: Option<String>,
    proposal_id: Option<String>,
    target_system: String,
    effect_name: Option<String>,
}

pub(crate) fn spawn(state: &AppState) {
    let Some(runner) = state.ci.clone() else {
        return;
    };
    let state = state.clone();
    tokio::spawn(async move {
        // Another image, lower limits or a deleted project may have left caches to remove.
        if let Ok(_permit) = runner.slot.acquire().await {
            ci::collect_caches(&state, &runner).await;
        }
        loop {
            match run_next(&state, &runner).await {
                Ok(true) => continue,
                Ok(false) => (),
                Err(error) => tracing::error!(%error, "sandbox job queue failed"),
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

async fn run_next(state: &AppState, runner: &Arc<Runner>) -> Result<bool, DbErr> {
    let Some(job) = Job::find_by_statement(statement(
        "SELECT id, project_id, kind, commit_id, before_commit, proposal_id, target_system, effect_name
         FROM sandbox_jobs WHERE id = coalesce(
             (SELECT min(id) FROM sandbox_jobs
              WHERE kind IN ('trunk', 'proposal') AND status = 'queued'
                AND target_system = ?1 AND required_labels = '[]'),
             (SELECT min(id) FROM sandbox_jobs
              WHERE kind = 'scratch' AND status = 'queued'
                AND target_system = ?1 AND required_labels = '[]'),
             (SELECT id FROM sandbox_jobs
              WHERE kind = 'eval' AND status = 'queued'
                AND target_system = ?1 AND required_labels = '[]'
              ORDER BY proposal_number IS NOT NULL, id LIMIT 1),
             (SELECT min(id) FROM sandbox_jobs
              WHERE kind = 'reproducibility' AND status = 'queued'
                AND target_system = ?1 AND required_labels = '[]')
         )",
        [local_system().into()],
    ))
    .one(&state.db)
    .await?
    else {
        return Ok(false);
    };
    let Ok(_permit) = runner.slot.acquire().await else {
        return Ok(false);
    };
    let claimed = state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET status = 'running' WHERE id = ? AND status = 'queued'",
            [job.id.into()],
        ))
        .await?;
    if claimed.rows_affected() == 0 {
        return Ok(true);
    }
    let mut result = execute(state, runner, &job).await.unwrap_or_else(|error| {
        tracing::warn!(job = job.id, project = job.project_id.as_str(), commit = %job.commit_id, error = format_args!("{error:#}"), "sandbox job failed");
        Outcome::without_manifest(CheckStatus::Error, format!("{error:#}"))
    });
    if result.log.len() > ci::MAX_LOG_BYTES {
        ci::prefix_tail(&mut result.log, ci::TRUNCATED);
    }
    // The image a manifest came from; the other columns do not depend on it.
    let image = result
        .manifest
        .is_some()
        .then(|| runner.machine.image_id().to_owned());
    state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET status = ?, manifest = ?, changes = ?, log = ?, image_id = ?, build_graph = ?, eval_stats = ?
             WHERE id = ?",
            [
                sea_orm::ActiveEnum::to_value(&result.status).into(),
                result.manifest.into(),
                result.changes.into(),
                result.log.into(),
                image.into(),
                result.build_graph.into(),
                result.eval_stats.into(),
                job.id.into(),
            ],
        ))
        .await?;
    ci::collect_caches(state, runner).await;
    if job.kind == JobKind::Proposal
        && let Some(proposal_id) = job.proposal_id.as_deref()
    {
        crate::server::lock_update::on_proposal_checks_finished(
            state,
            &job.project_id,
            proposal_id,
            &job.commit_id,
            result.status == CheckStatus::Passed,
        )
        .await;
    }
    Ok(true)
}

struct Outcome {
    status: CheckStatus,
    manifest: Option<String>,
    changes: Option<String>,
    log: String,
    build_graph: Option<String>,
    eval_stats: Option<String>,
}

impl Outcome {
    fn without_manifest(status: CheckStatus, log: String) -> Self {
        Self {
            status,
            log,
            manifest: None,
            changes: None,
            build_graph: None,
            eval_stats: None,
        }
    }
}

async fn execute(state: &AppState, runner: &Arc<Runner>, job: &Job) -> anyhow::Result<Outcome> {
    if job.kind == JobKind::Reproducibility {
        return run_reproducibility(state, runner, job).await;
    }
    if job.kind == JobKind::Scratch {
        return run_scratch(state, runner, job).await;
    }
    if let Some(proposal) = &job.proposal_id {
        let base = job
            .before_commit
            .as_deref()
            .context("Missing proposal check base")?;
        ensure!(
            ci::claim(&state.db, proposal, &job.commit_id, base).await?,
            "Sandbox check slot is busy"
        );
        let updates = ci::live_updates(runner, proposal.clone(), &job.commit_id);
        let status = ci::run(
            state,
            runner,
            proposal.clone(),
            job.commit_id.clone(),
            Some(job.id),
            updates,
        )
        .await;
        // Proposal state and its live log are finalized in proposal_ci_runs.
        return Ok(Outcome::without_manifest(status, String::new()));
    }
    run_flake(state, runner, job).await
}

async fn run_scratch(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    let source = checkout.source();
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome::without_manifest(
            CheckStatus::Passed,
            ci::NO_FLAKE.into(),
        ));
    }
    let vm = guest::start(
        state,
        runner,
        &job.project_id,
        &source,
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await?;
    let mut log = String::new();
    let res = async {
        let (status, checks, _, build_graph) =
            guest::check_with_options(&vm, &[], true, None).await;
        log.push_str(&checks);
        if matches!(status, CheckStatus::Failed | CheckStatus::TimedOut) {
            super::ci_debug::capture_failure_snapshot(
                state,
                job.id,
                &job.project_id,
                &job.commit_id,
                &job.target_system,
                &vm,
                build_graph.as_deref(),
            )
            .await;
        }
        Ok(Outcome {
            status,
            manifest: None,
            changes: None,
            log,
            build_graph,
            eval_stats: None,
        })
    }
    .await;
    vm.close().await;
    res
}

async fn run_reproducibility(
    state: &AppState,
    runner: &Runner,
    job: &Job,
) -> anyhow::Result<Outcome> {
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    let source = checkout.source();
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome::without_manifest(
            CheckStatus::Passed,
            ci::NO_FLAKE.into(),
        ));
    }
    let vm = guest::start(
        state,
        runner,
        &job.project_id,
        &source,
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await?;
    let mut log = String::new();
    let selector = job.effect_name.as_deref().unwrap_or(PACKAGES);
    let target_system = job.target_system.as_str();
    let res = async {
        let manifest = match evaluate(&vm).await {
            Ok((m, diag)) => {
                log.push_str(&diag);
                m
            }
            Err((status, err)) => {
                log.push_str(&err);
                return Ok(Outcome::without_manifest(status, log));
            }
        };
        let matching: Vec<&FlakeOutput> = manifest
            .outputs
            .iter()
            .filter(|o| {
                o.kind == selector
                    && o.error.is_none()
                    && o.derivation.is_some()
                    && o.system.as_deref() == Some(target_system)
            })
            .collect();
        let drvs: Vec<&str> = matching
            .iter()
            .filter_map(|o| o.derivation.as_deref())
            .collect();
        let entries = guest::rebuild(&vm, &drvs).await?;
        let mut any_diff_or_fail = false;
        for (out, entry) in matching.iter().zip(entries.iter()) {
            if entry.status != "reproducible" {
                any_diff_or_fail = true;
            }
            let _ = writeln!(log, "rebuild {}.{}: {}", out.kind, out.name, entry.status);
            let _ = super::ci_repro::record_result(
                &state.db,
                &state.data_dir,
                &job.project_id,
                &job.commit_id,
                target_system,
                &out.name,
                &entry.drv_path,
                entry.store_path.as_deref(),
                entry.status,
                entry.original_nar.as_deref(),
                entry.check_nar.as_deref(),
                Some(&entry.log),
            )
            .await;
        }
        let _ = super::ci_repro::purge_expired_nars(&state.db, now_millis()).await;
        Ok(Outcome::without_manifest(
            if any_diff_or_fail {
                CheckStatus::Failed
            } else {
                CheckStatus::Passed
            },
            log,
        ))
    }
    .await;
    vm.close().await;
    res
}

async fn run_flake(state: &AppState, runner: &Runner, job: &Job) -> anyhow::Result<Outcome> {
    let trunk = job.kind == JobKind::Trunk;
    let (before, mut log) = match job.before_commit.as_deref() {
        Some(commit) => match previous_manifest(state, runner, &job.project_id, commit).await {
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
    let baseline = if trunk && job.before_commit.is_none() {
        Some(&empty)
    } else {
        before.as_ref()
    };
    let checkout = ci::export_source(state, &job.project_id, &job.commit_id).await?;
    let source = checkout.source();
    if !checkout.has_nix_entrypoint()? {
        return Ok(Outcome {
            status: CheckStatus::Passed,
            manifest: Some(serde_json::to_string(&empty)?),
            changes: baseline
                .map(|old| serde_json::to_string(&compare(old, &empty)))
                .transpose()?,
            log: ci::NO_FLAKE.into(),
            build_graph: None,
            eval_stats: None,
        });
    }
    let access = if trunk {
        CacheAccess::ReadWrite
    } else {
        CacheAccess::Read
    };
    let vm = guest::start(
        state,
        runner,
        &job.project_id,
        &source,
        &checkout.cache(),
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
                let mut build_graph = None;
                // Checks still run if manifest evaluation fails for one output. Never guess a diff.
                if trunk && status != CheckStatus::TimedOut {
                    let (_, checks, _, graph) = guest::check(&vm, &[], None).await;
                    log.push_str("\n\nChecks:\n");
                    log.push_str(&checks);
                    build_graph = graph;
                }
                return Ok(Outcome {
                    status,
                    log,
                    manifest: None,
                    changes: None,
                    build_graph,
                    eval_stats: None,
                });
            }
        };
        let target_system = job.target_system.as_str();
        let changes = baseline.map(|old| compare(old, &manifest));
        let has_local_eval_error = manifest.outputs.iter().any(|output| {
            output.error.is_some()
                && output
                    .system
                    .as_deref()
                    .is_none_or(|system| system == target_system)
        });
        let (status, build_graph) = if trunk {
            let cache_dev_shells = project_caches_dev_shells(&state.db, &job.project_id).await;
            let packages = packages_to_build(
                &manifest,
                changes.as_deref(),
                target_system,
                cache_dev_shells,
            );
            let _ = writeln!(
                log,
                "Building {} changed {} derivation(s) and running flake checks.",
                packages.len(),
                target_system
            );
            let (mut status, checks, _, build_graph) = guest::check(&vm, &packages, None).await;
            log.push_str(&checks);
            // A trunk build records the outputs it published for the exact commit, so a release
            // of this commit can pin them as package downloads.
            if status == CheckStatus::Passed && !packages.is_empty() {
                let (cache_log, published) =
                    publish_cache(state, runner, &vm, &checkout.project, &packages).await;
                log.push_str(&cache_log);
                if let Err(error) = record_published(
                    state,
                    &checkout.project,
                    &job.commit_id,
                    &manifest,
                    &published,
                )
                .await
                {
                    let _ = write!(
                        log,
                        "\nNix binary cache: could not record the build's outputs: {error:#}"
                    );
                }
            }
            if has_local_eval_error && status == CheckStatus::Passed {
                status = CheckStatus::Failed;
            }
            if status == CheckStatus::Passed {
                let default_bm: String = state
                    .db
                    .query_one_raw(statement(
                        "SELECT default_bookmark FROM projects WHERE id = ?",
                        [job.project_id.as_str().into()],
                    ))
                    .await
                    .ok()
                    .flatten()
                    .and_then(|r| r.try_get_by_index(0).ok())
                    .unwrap_or_else(|| "main".to_owned());
                if let Err(err) = super::ci_effects::enqueue_effects_for_push(
                    state,
                    &job.project_id,
                    &default_bm,
                    &job.commit_id,
                    &job.id.to_string(),
                    &manifest.outputs,
                )
                .await
                {
                    let _ = writeln!(log, "\nEffects: failed to enqueue push effects: {err:#}");
                }
            }
            (status, build_graph)
        } else if has_local_eval_error {
            (CheckStatus::Failed, None)
        } else {
            (CheckStatus::Passed, None)
        };
        Ok(Outcome {
            status,
            eval_stats: manifest.stats_json(),
            manifest: Some(serde_json::to_string(&manifest)?),
            changes: changes
                .map(|changes| serde_json::to_string(&changes))
                .transpose()?,
            log,
            build_graph,
        })
    }
    .await;
    vm.close().await;
    result
}

/// A store path a trunk build published: enough to pin it as a release download and construct its
/// runtime closure snapshot.
pub(super) struct Published {
    pub(super) store_path: String,
    pub(super) nar_hash: String,
    pub(super) nar_sha256: String,
    pub(super) nar_size: i64,
    pub(super) deriver: Option<String>,
    pub(super) references: Vec<String>,
}

/// Exports the built packages and their runtime closures from the guest and publishes them to
/// the project's Nix binary cache. The host validates the whole export (hashes, sizes,
/// references) before it signs any of it, then publishes one NAR at a time; a failure is reported
/// in the build log, never silently. Returns the log and the entries that were published.
async fn publish_cache(
    state: &AppState,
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
    publish_bundle(&state.nix_cache, project, bundle).await
}

/// Publishes the entries of a validated export, as [`publish_cache`] says.
pub(super) async fn publish_bundle(
    cache: &nix_cache::Cache,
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
                continue;
            }
        };
        let export = entry.export();
        let Ok(nar_size) = i64::try_from(export.nar_size) else {
            let _ = writeln!(
                log,
                "\nNix binary cache: the NAR of {} is too large to record",
                export.store_path
            );
            continue;
        };
        match nix_cache::publish(&project.storage, cache, project.id, &entry).await {
            Ok(()) => published.push(Published {
                store_path: export.store_path.clone(),
                nar_hash: export.nar_hash.clone(),
                nar_sha256: hex::encode(entry.nar_sha256()),
                nar_size,
                deriver: export.deriver.clone(),
                references: export.references.clone(),
            }),
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not publish {}: {error}",
                    export.store_path
                );
            }
        }
    }
    let _ = writeln!(
        log,
        "\nNix binary cache: published {} of {} store path(s).",
        published.len(),
        bundle.len()
    );
    (log, published)
}

/// Runs `work`, which hashes or reads files, on a blocking thread.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Records the outputs of `manifest`'s packages in `published` as this commit's builds, keyed by
/// attribute and system. Only a top-level package output is recorded: its deriver is the
/// manifest output's derivation, so runtime-closure entries (which share no such deriver) are
/// skipped.
pub(super) async fn record_published(
    state: &AppState,
    project: &Project,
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
            let entry = published
                .iter()
                .find(|entry| entry.deriver.as_deref() == Some(derivation))?;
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
    project
        .storage
        .record_builds(project.id, commit, &builds, now)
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
        project
            .storage
            .record_closure_snapshots(project.id, commit, &snapshots, now)
            .await
            .context("record the build's closure snapshots")?;
        let pid = crate::server::proposals::rows::project_id(project);
        crate::server::ci_cve::scan_and_store_snapshots(state, &pid, commit, &snapshots).await;
    }
    Ok(())
}

/// Computes changed `packages` derivations for a proposal check relative to `trunk()` (bounded by
/// `max_packages`), returning `(derivation_paths, Vec<(derivation_path, attr, system)>)`.
pub(super) async fn proposal_changed_packages(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    head_manifest_json: &str,
    max_packages: usize,
) -> (Vec<String>, Vec<(String, String, String)>) {
    let Ok(head_manifest) = decode_stored_manifest(head_manifest_json) else {
        return (Vec::new(), Vec::new());
    };
    let target_system = local_system();
    let base_manifest = match state.registry.snapshot(&project.key).await {
        Ok(snap) => match snap.resolve("trunk()").await {
            Ok(base_id) => {
                let base_hex = base_id.hex();
                match saved_manifest_for_commit(&state.db, project_id.as_str(), &base_hex).await {
                    Ok(Some(json)) => decode_stored_manifest(&json).ok(),
                    _ => None,
                }
            }
            Err(_) => None,
        },
        Err(_) => None,
    };
    let changes = base_manifest
        .as_ref()
        .map(|before| compare(before, &head_manifest));
    let mut drvs: Vec<String> =
        packages_to_build(&head_manifest, changes.as_deref(), target_system, false)
            .into_iter()
            .take(max_packages)
            .map(str::to_owned)
            .collect();
    drvs.sort();
    drvs.dedup();
    let mapping: Vec<(String, String, String)> = head_manifest
        .outputs
        .iter()
        .filter(|o| o.kind == PACKAGES)
        .filter_map(|o| {
            let drv = o.derivation.as_deref()?;
            let sys = o.system.as_deref()?;
            if drvs.iter().any(|d| d == drv) {
                Some((drv.to_owned(), o.name.clone(), sys.to_owned()))
            } else {
                None
            }
        })
        .collect();
    (drvs, mapping)
}

/// Parses `playpen-nix-closure-snapshot` JSON output from a proposal check, saves the runtime
/// closure snapshots (without binary cache publication), and scans them for CVEs (§9).
pub(super) async fn record_proposal_snapshots(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    commit: &str,
    drv_to_output: &[(String, String, String)],
    snap_bytes: &[u8],
) {
    #[derive(serde::Deserialize)]
    struct SnapEntry {
        deriver: Option<String>,
        snapshot: ClosureSnapshot,
    }
    #[derive(serde::Deserialize)]
    struct SnapPayload {
        snapshots: Vec<SnapEntry>,
    }
    let Ok(payload) = serde_json::from_slice::<SnapPayload>(snap_bytes) else {
        return;
    };
    let mut rows = Vec::new();
    for entry in payload.snapshots {
        let Some(deriver) = entry.deriver.as_deref() else {
            continue;
        };
        let Some(json) = entry.snapshot.to_json() else {
            continue;
        };
        for (drv, attr, system) in drv_to_output {
            if drv == deriver {
                rows.push((attr.clone(), system.clone(), json.clone()));
            }
        }
    }
    if rows.is_empty() {
        return;
    }
    let now = now_millis();
    if let Err(err) = project
        .storage
        .record_closure_snapshots(project.id, commit, &rows, now)
        .await
    {
        tracing::warn!(%err, "failed storing proposal closure snapshots");
        return;
    }
    crate::server::ci_cve::scan_and_store_snapshots(state, project_id, commit, &rows).await;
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
    project: &ProjectId,
    commit: &str,
) -> anyhow::Result<Manifest> {
    let image = runner.machine.image_id();
    match saved_manifest(&state.db, project.as_str(), commit, image).await? {
        Some(saved) => {
            decode_stored_manifest(&saved).context("Could not read the saved evaluation")
        }
        None => evaluate_baseline(state, runner, project, commit).await,
    }
}

async fn evaluate_baseline(
    state: &AppState,
    runner: &Runner,
    project: &ProjectId,
    commit: &str,
) -> anyhow::Result<Manifest> {
    let checkout = ci::export_source(state, project, commit).await?;
    let source = checkout.source();
    if !checkout.has_nix_entrypoint()? {
        return Ok(Manifest::default());
    }
    // Use the same mount path as the new revision: the path participates in Nix identities.
    let vm = guest::start(
        state,
        runner,
        project,
        &source,
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await?;
    let result = evaluate(&vm)
        .await
        .map(|(manifest, _)| manifest)
        .map_err(|(_, log)| anyhow::anyhow!(log));
    vm.close().await;
    result
}

async fn evaluate(vm: &PreparedGuest) -> Result<(Manifest, String), (CheckStatus, String)> {
    let (bytes, diagnostic, duration_ms, peak_rss_bytes) = guest::evaluate(vm).await?;
    match parse_manifest(&bytes) {
        Ok(mut manifest) => {
            if let Some(stats) = manifest.stats.as_mut() {
                stats.duration_ms = i64::try_from(duration_ms).ok();
                stats.peak_rss_bytes = peak_rss_bytes.and_then(|b| i64::try_from(b).ok());
            }
            Ok((manifest, diagnostic))
        }
        Err(error) => Err((
            CheckStatus::Error,
            ci::with_detail(format!("{error:#}"), &diagnostic),
        )),
    }
}

/// Returns the latest trunk commit ID and its decoded manifest for `project_id`, if any.
pub(super) async fn latest_trunk_commit_and_manifest(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> Result<Option<(String, Manifest)>, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        commit_id: String,
        manifest: String,
    }
    let row = Row::find_by_statement(statement(
        "SELECT commit_id, manifest FROM sandbox_jobs
         WHERE project_id = ? AND kind IN ('trunk', 'eval') AND manifest IS NOT NULL
         ORDER BY CASE kind WHEN 'trunk' THEN 0 ELSE 1 END, id DESC LIMIT 1",
        [project_id.as_str().into()],
    ))
    .one(db)
    .await?;
    Ok(row.and_then(|r| {
        decode_stored_manifest(&r.manifest)
            .ok()
            .map(|m| (r.commit_id, m))
    }))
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

async fn project_caches_dev_shells(db: &DatabaseConnection, project_id: &ProjectId) -> bool {
    db.query_one_raw(statement(
        "SELECT cache_dev_shells FROM projects WHERE id = ?",
        [project_id.as_str().into()],
    ))
    .await
    .ok()
    .flatten()
    .and_then(|row| row.try_get_by_index::<bool>(0).ok())
    .unwrap_or(true)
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
    let cache_dev_shells = project_caches_dev_shells(&state.db, &project.id).await;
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
    let entry = |(kind, system, name): (&str, Option<&str>, &str),
                 change,
                 drv_diff: Option<DrvDiff>| FlakeChange {
        kind: kind.to_owned(),
        system: system.map(str::to_owned),
        name: name.to_owned(),
        change,
        closure_diff: None,
        drv_diff,
    };
    let mut result = Vec::new();
    for (&key, drv) in &after {
        match before.get(&key) {
            None => result.push(entry(key, Change::Added, None)),
            Some(previous) if previous != drv => {
                let drv_diff = match (*previous, *drv) {
                    (Some(old_drv), Some(new_drv)) => old
                        .drvs
                        .get(old_drv)
                        .zip(new.drvs.get(new_drv))
                        .map(|(a, b)| DrvDiff::between(a, b)),
                    _ => None,
                };
                result.push(entry(key, Change::Modified, drv_diff));
            }
            Some(_) => (),
        }
    }
    result.extend(
        before
            .keys()
            .filter(|key| !after.contains_key(*key))
            .map(|&key| entry(key, Change::Removed, None)),
    );
    result
        .sort_unstable_by(|a, b| (&a.kind, &a.system, &a.name).cmp(&(&b.kind, &b.system, &b.name)));
    result
}

fn packages_to_build<'a>(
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
            drvs: BTreeMap::new(),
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
            "CREATE TABLE projects (id TEXT PRIMARY KEY);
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

            let (log, published) = publish_bundle(
                &f.state.nix_cache,
                &checkout.project,
                bundle(&store_path, &derivation),
            )
            .await;
            record_published(&f.state, &checkout.project, &commit, &manifest, &published)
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
        // Older jobs stored no diffs.
        let old = r#"[{"kind":"packages","system":null,"name":"app","change":"modified"}]"#;
        let read = stored_changes(old).unwrap();
        assert!(read[0].drv_diff.is_none() && read[0].closure_diff.is_none());
    }

    #[tokio::test]
    async fn binary_cache_gc_protects_reachable_closures_and_reclaims_unreferenced_nars() {
        let f = ProjectFixture::new("alice/cache-gc").await;
        let project = f.project().await;
        let app_hash = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let dep_hash = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let orphan_hash = "cccccccccccccccccccccccccccccccc";
        let app_path = format!("/nix/store/{app_hash}-app-1.0");
        let dep_path = format!("/nix/store/{dep_hash}-dep-1.0");
        let orphan_path = format!("/nix/store/{orphan_hash}-orphan-0.1");

        let app_narinfo =
            format!("StorePath: {app_path}\nURL: nar/app.nar\nReferences: {dep_hash}-dep-1.0\n");
        let dep_narinfo = format!("StorePath: {dep_path}\nURL: nar/dep.nar\nReferences:\n");
        let orphan_narinfo =
            format!("StorePath: {orphan_path}\nURL: nar/orphan.nar\nReferences:\n");

        project
            .storage
            .put_nar(
                project.id,
                app_hash,
                "nar-app",
                &app_narinfo,
                b"app-bytes",
                1,
            )
            .await
            .unwrap();
        project
            .storage
            .put_nar(
                project.id,
                dep_hash,
                "nar-dep",
                &dep_narinfo,
                b"dep-bytes",
                1,
            )
            .await
            .unwrap();
        project
            .storage
            .put_nar(
                project.id,
                orphan_hash,
                "nar-orphan",
                &orphan_narinfo,
                b"orphan-bytes",
                1,
            )
            .await
            .unwrap();

        project
            .storage
            .record_builds(
                project.id,
                "commit-keep",
                &[crate::server::storage::BuildArtifact {
                    kind: PACKAGES.into(),
                    attr: "app".into(),
                    system: BUILD_SYSTEM.into(),
                    store_path: app_path.clone(),
                    nar_hash: "nar-app".into(),
                    nar_sha256: "00".into(),
                    nar_size: 9,
                }],
                10,
            )
            .await
            .unwrap();
        project
            .storage
            .record_builds(
                project.id,
                "commit-old",
                &[crate::server::storage::BuildArtifact {
                    kind: PACKAGES.into(),
                    attr: "orphan".into(),
                    system: BUILD_SYSTEM.into(),
                    store_path: orphan_path,
                    nar_hash: "nar-orphan".into(),
                    nar_sha256: "11".into(),
                    nar_size: 12,
                }],
                5,
            )
            .await
            .unwrap();

        let keep: HashSet<String> = ["commit-keep".to_owned()].into_iter().collect();
        assert_eq!(
            project
                .storage
                .preview_binary_cache_gc(project.id, &keep)
                .await
                .unwrap(),
            (1, 2),
            "app + transitive dep should be protected, orphan reclaimable"
        );
        assert_eq!(
            project
                .storage
                .gc_binary_cache(project.id, &keep)
                .await
                .unwrap(),
            (1, 2)
        );
        assert!(
            project
                .storage
                .read_narinfo(project.id, app_hash)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            project
                .storage
                .read_narinfo(project.id, dep_hash)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            project
                .storage
                .read_narinfo(project.id, orphan_hash)
                .await
                .unwrap()
                .is_none()
        );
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
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();

        queue_trunk(
            &f.state.db,
            &project_id,
            7,
            None,
            "0000000000000000000000000000000000000007",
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
