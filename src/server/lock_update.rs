//! On-demand and scheduled Nix lockfile update proposals for `flake.lock` and
//! `.tack/pins.lock.json`.
//!
//! Resolves upstream commits for GitHub inputs (via the GitHub REST API + codeload tarballs) and
//! same-instance Shelter projects (directly from local jj storage), computes exact Nix NAR
//! SHA-256 hashes in pure Rust without executing any untrusted repository code, rewrites the
//! lockfile, and opens or updates a single server-signed proposal targeting trunk via
//! [`crate::server::proposals::file_edit::save`]. In `flake.lock`, an update replaces an input with
//! everything below it, as `nix flake update` does ([`crate::server::flake_lock`]).
//!
//! The commit of a Shelter project goes into the lock file of another one only if the user of the
//! update can read that project and, when it is private, its maintainers allow it as an input.
//!
//! # Merging without a person
//!
//! With `auto_merge`, [`on_proposal_checks_finished`] merges the proposal in the name of the
//! maintainer who saved the schedule. Nobody looked at it, so everything has to be known: each check
//! and the evaluation of the commit passed, the scan for vulnerabilities ran and found no new one,
//! and the updater wrote every commit of the stack (`lock_update_commits`). A commit of anyone else
//! would land with the rights of that maintainer.
//!
//! # Pins of Tack
//!
//! `tack update` does more for some pins than to lock the newest commit: it verifies signatures,
//! follows tags, applies patches, and leaves frozen ones alone. [`tack::TackInput::hold`] knows them,
//! and an update skips them and says so. The settings can change after an update was proposed, so
//! [`merge_refusal`] looks at them again.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{BufWriter, Read, Seek as _, Write as _};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::DateTime;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult};
use serde_json::{Map as JsonMap, Value as JsonValue};
use sha2::{Digest as _, Sha256};
use shelter_proto::ids::is_lower_hex;
use tar::EntryType;
use tokio::io::AsyncWriteExt as _;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{CheckStatus, recorded_run};
use crate::server::ci_automation::{ProposalNixImpact, proposal_nix_impact_inner};
use crate::server::ci_shelter_pins::{self, OutputAudience};
use crate::server::entities::proposal;
use crate::server::enums::{ProposalMergeStrategy, ProposalState};
use crate::server::error::{ApiError, ApiResult};
use crate::server::flake_lock::{self, Declarations, FlakeFiles, FlakeSource, LockTree};
use crate::server::projects;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::merge;
use crate::server::proposals::rows as proposal_rows;
use crate::server::query::statement;
use crate::server::repo::files::PathRead;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::tack;
use crate::server::typeid::{ProjectId, ProposalId, UserId};

/// How often the background scheduler checks for due lockfile update schedules.
const SCHEDULER_POLL: Duration = Duration::from_secs(300);

/// Maximum compressed tarball download size (128 MiB).
const MAX_TARBALL_DOWNLOAD: usize = 128 << 20;

/// Maximum uncompressed tar size when computing a NAR hash (512 MiB).
const MAX_UNCOMPRESSED_TAR: usize = 512 << 20;

/// Maximum files/entries in one tarball when computing a NAR hash.
const MAX_NAR_ENTRIES: usize = 200_000;

/// Most folders that an entry of a tarball is in. Hashing it recurses into each.
const MAX_NAR_DEPTH: usize = 512;

/// Most `flake.nix` and `flake.lock` files kept of a tarball, for flakes in folders of it.
const MAX_FLAKE_FILES: usize = 64;

/// Most commits of a proposal that is merged without a person.
const MAX_AUTO_MERGE_COMMITS: usize = 128;

/// Maximum inputs updated in a single run.
const MAX_UPDATES_PER_RUN: usize = 64;

/// Most inputs that one run looks for updates of.
const MAX_CHECKED_PER_RUN: usize = 512;

/// How long a run looks for updates. What it found until then is proposed, and the next run goes on:
/// other projects wait for this one.
const MAX_RUN: Duration = Duration::from_secs(600);

/// Most runs at once.
static RUNS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);

/// The projects of the runs that go on or wait. One project gets one of [`RUNS`] at most.
static RUNNING: LazyLock<Mutex<HashSet<ProjectId>>> = LazyLock::new(Mutex::default);

/// Most source trees that are hashed at once. The files of each take up to [`MAX_UNCOMPRESSED_TAR`] of
/// disk, and the names of [`MAX_NAR_ENTRIES`] of them memory.
static HASHES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);

/// When a schedule tries again after a run that could not check every input.
const RETRY: i64 = DAY_MS;

/// The inputs that a message names.
const MAX_NAMED: usize = 5;

const DAY_MS: i64 = 86_400_000;
const WEEK_MS: i64 = 7 * DAY_MS;
const MONTH_MS: i64 = 30 * DAY_MS;

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockUpdateCadence {
    Daily,
    #[default]
    Weekly,
    Monthly,
}

impl LockUpdateCadence {
    fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "daily" => Self::Daily,
            "monthly" => Self::Monthly,
            _ => Self::Weekly,
        }
    }

    fn interval_millis(self) -> i64 {
        match self {
            Self::Daily => DAY_MS,
            Self::Weekly => WEEK_MS,
            Self::Monthly => MONTH_MS,
        }
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LockUpdateTarget {
    #[default]
    Auto,
    Tack,
    Flake,
}

impl LockUpdateTarget {
    fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Tack => "tack",
            Self::Flake => "flake",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "tack" => Self::Tack,
            "flake" => Self::Flake,
            _ => Self::Auto,
        }
    }
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdatedInputSummary {
    pub name: String,
    pub old_rev: String,
    pub new_rev: String,
    pub source: String,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockUpdateStatus {
    pub has_flake_lock: bool,
    pub has_tack_lock: bool,
    pub can_maintain: bool,
    pub web_commits_allowed: bool,
    pub enabled: bool,
    pub cadence: LockUpdateCadence,
    pub target: LockUpdateTarget,
    pub filter_inputs: String,
    pub auto_merge: bool,
    pub open_proposal_number: Option<i32>,
    pub last_run_at: Option<i64>,
    pub next_run_at: Option<i64>,
    pub last_status: Option<String>,
    pub last_message: Option<String>,
    pub last_proposal_number: Option<i32>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct SaveLockUpdateSchedule {
    pub path: String,
    pub enabled: bool,
    pub cadence: LockUpdateCadence,
    pub target: LockUpdateTarget,
    pub filter_inputs: String,
    pub auto_merge: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LockUpdateRunResult {
    pub lock_file: String,
    pub updated: Vec<UpdatedInputSummary>,
    /// Inputs that stay as they are on purpose, each with the reason.
    pub skipped: Vec<String>,
    /// Inputs whose newest commit could not be found or read, each with the reason.
    pub failed: Vec<String>,
    pub proposal_number: Option<i32>,
    pub reused_proposal: bool,
    pub message: String,
}

#[derive(Clone, Debug, Default)]
struct ScheduleRow {
    enabled: bool,
    cadence: LockUpdateCadence,
    target: LockUpdateTarget,
    filter_inputs: String,
    auto_merge: bool,
    actor_user_id: Option<String>,
    open_proposal_number: Option<i32>,
    last_run_at: Option<i64>,
    next_run_at: Option<i64>,
    last_status: Option<String>,
    last_message: Option<String>,
    last_proposal_number: Option<i32>,
}

/// Creates the `lock_update_schedules` table if it does not exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS lock_update_schedules (
             project_id TEXT PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
             enabled INTEGER NOT NULL DEFAULT 0,
             cadence TEXT NOT NULL DEFAULT 'weekly',
             target TEXT NOT NULL DEFAULT 'auto',
             filter_inputs TEXT NOT NULL DEFAULT '',
             auto_merge INTEGER NOT NULL DEFAULT 0,
             actor_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
             open_proposal_number INTEGER,
             last_run_at INTEGER,
             next_run_at INTEGER,
             last_status TEXT,
             last_message TEXT,
             last_proposal_number INTEGER
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    // Additive migration for databases created before `auto_merge` existed.
    let cols = db
        .query_all_raw(statement(
            "SELECT name FROM pragma_table_info('lock_update_schedules')",
            [],
        ))
        .await?;
    let has_auto_merge = cols
        .iter()
        .any(|r| r.try_get_by_index::<String>(0).ok().as_deref() == Some("auto_merge"));
    if !has_auto_merge {
        db.execute_raw(statement(
            "ALTER TABLE lock_update_schedules ADD COLUMN auto_merge INTEGER NOT NULL DEFAULT 0",
            [],
        ))
        .await?;
    }
    // The commits that the updater wrote, and the proposals whose text shows the impact of theirs.
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS lock_update_commits (
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             PRIMARY KEY (project_id, commit_id)
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS lock_update_proposals (
             proposal_id TEXT PRIMARY KEY REFERENCES proposals (id) ON DELETE CASCADE,
             created_at INTEGER NOT NULL
         ) WITHOUT ROWID",
        [],
    ))
    .await?;
    Ok(())
}

/// Records that the updater wrote `commit`: see [`only_updates`].
pub(crate) async fn record_update(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    commit: &CommitId,
) -> ApiResult<()> {
    db.execute_raw(statement(
        "INSERT INTO lock_update_commits (project_id, commit_id, created_at) VALUES (?, ?, ?)
         ON CONFLICT DO NOTHING",
        [
            project_id.as_str().into(),
            commit.hex().into(),
            now_millis().into(),
        ],
    ))
    .await?;
    Ok(())
}

/// Records the proposal of a commit that Shelter computed. Its text shows the impact once the checks
/// end.
pub(crate) async fn record_proposal(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    saved: &file_edit::Saved,
) -> ApiResult<()> {
    let now = now_millis();
    if let Some(number) = saved.proposal
        && let Some(row) = proposal_rows::by_number(db, project_id, number).await?
    {
        db.execute_raw(statement(
            "INSERT INTO lock_update_proposals (proposal_id, created_at) VALUES (?, ?)
             ON CONFLICT DO NOTHING",
            [row.proposal.id.as_str().into(), now.into()],
        ))
        .await?;
    }
    Ok(())
}

/// Spawns the periodic background task that runs due lockfile update schedules.
pub fn spawn_scheduler(state: AppState) {
    state.background.clone().every(SCHEDULER_POLL, move || {
        let state = state.clone();
        async move {
            if let Err(err) = run_due_schedules(&state, now_millis()).await {
                tracing::warn!("scheduled lockfile updates failed: {err}");
            }
        }
    });
}

/// Runs every enabled schedule whose `next_run_at <= now`. Returns how many projects were processed.
pub async fn run_due_schedules(state: &AppState, now: i64) -> ApiResult<usize> {
    let resolver = Arc::new(HttpUpstreamResolver::default_live(&state.data_dir));
    run_due_schedules_with(state, now, resolver).await
}

async fn run_due_schedules_with(
    state: &AppState,
    now: i64,
    resolver: Arc<dyn UpstreamResolver>,
) -> ApiResult<usize> {
    let rows = state
        .db
        .query_all_raw(statement(
            "SELECT s.project_id, p.path, s.cadence, s.target, s.filter_inputs, s.actor_user_id
             FROM lock_update_schedules s
             JOIN projects p ON p.id = s.project_id
             WHERE s.enabled = 1 AND s.next_run_at IS NOT NULL AND s.next_run_at <= ?",
            [now.into()],
        ))
        .await?;
    let mut processed = 0usize;
    for row in rows {
        let Ok(project_id_str) = row.try_get_by_index::<String>(0) else {
            continue;
        };
        let Ok(path_str) = row.try_get_by_index::<String>(1) else {
            continue;
        };
        let cadence = row
            .try_get_by_index::<String>(2)
            .map(|s| LockUpdateCadence::parse(&s))
            .unwrap_or_default();
        let target = row
            .try_get_by_index::<String>(3)
            .map(|s| LockUpdateTarget::parse(&s))
            .unwrap_or_default();
        let filter_inputs = row.try_get_by_index::<String>(4).unwrap_or_default();
        let actor_str = row.try_get_by_index::<Option<String>>(5).ok().flatten();

        // Advance next_run_at first so a slow or failing run never hot-loops every 5 minutes.
        let next_run = now.saturating_add(cadence.interval_millis());
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE lock_update_schedules SET next_run_at = ? WHERE project_id = ?",
                [next_run.into(), project_id_str.as_str().into()],
            ))
            .await;

        let Some(actor_id) = actor_str.and_then(|s| s.parse::<UserId>().ok()) else {
            record_run_outcome(
                &state.db,
                &project_id_str,
                now,
                "error",
                "Schedule has no active maintainer account configured.",
                None,
                None,
            )
            .await;
            continue;
        };
        let Ok(project_id) = project_id_str.parse::<ProjectId>() else {
            continue;
        };
        let Ok(actor_user) = crate::server::auth::active_user(state, &actor_id).await else {
            record_run_outcome(
                &state.db,
                &project_id_str,
                now,
                "error",
                "Scheduled maintainer account is no longer active.",
                None,
                None,
            )
            .await;
            continue;
        };
        let can_maintain = projects::can_maintain(&state.db, &project_id, &actor_user)
            .await
            .unwrap_or(false);
        if !can_maintain {
            record_run_outcome(
                &state.db,
                &project_id_str,
                now,
                "error",
                "Configured user is no longer a project maintainer.",
                None,
                None,
            )
            .await;
            continue;
        }
        let Some(project_path) = ProjectPath::parse(&path_str) else {
            continue;
        };
        processed += 1;
        match execute_lock_update(
            state,
            &actor_id,
            &project_path,
            target,
            &filter_inputs,
            resolver.as_ref(),
        )
        .await
        {
            Ok(result) => {
                tracing::info!(
                    project = %project_path,
                    updated = result.updated.len(),
                    failed = result.failed.len(),
                    proposal = ?result.proposal_number,
                    "scheduled lockfile update finished"
                );
                if !result.failed.is_empty() {
                    retry_soon(&state.db, &project_id_str, now).await;
                }
            }
            // That run records how it ends.
            Err(err) if err.code == RUNS_ALREADY => {
                retry_soon(&state.db, &project_id_str, now).await;
            }
            Err(err) => {
                tracing::warn!(
                    project = %project_path,
                    error = %err,
                    "scheduled lockfile update failed"
                );
                record_run_outcome(
                    &state.db,
                    &project_id_str,
                    now,
                    "error",
                    &truncate_msg(&err.to_string(), 300),
                    None,
                    None,
                )
                .await;
                retry_soon(&state.db, &project_id_str, now).await;
            }
        }
    }
    Ok(processed)
}

/// Brings the next run of a schedule forward after one that failed: a month is long to wait for the
/// end of an outage.
async fn retry_soon(db: &DatabaseConnection, project_id: &str, now: i64) {
    let sql = "UPDATE lock_update_schedules SET next_run_at = min(next_run_at, ?)
         WHERE project_id = ? AND enabled = 1";
    let retry = db.execute_raw(statement(sql, [(now + RETRY).into(), project_id.into()]));
    if let Err(err) = retry.await {
        tracing::warn!("a lockfile update can't be tried again soon: {err}");
    }
}

/// The error code of a run while another one of the project goes on.
const RUNS_ALREADY: &str = "update_running";

/// The place of a project in [`RUNNING`].
struct Running(ProjectId);

impl Running {
    fn start(project: &ProjectId) -> ApiResult<Self> {
        if !RUNNING.lock().insert(project.clone()) {
            return Err(ApiError::conflict(
                RUNS_ALREADY,
                "An update of the lockfile is running already.",
            ));
        }
        Ok(Self(project.clone()))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.lock().remove(&self.0);
    }
}

async fn read_schedule(db: &DatabaseConnection, project_id: &str) -> ApiResult<ScheduleRow> {
    let row = db
        .query_one_raw(statement(
            "SELECT enabled, cadence, target, filter_inputs, open_proposal_number,
                    last_run_at, next_run_at, last_status, last_message, last_proposal_number,
                    auto_merge, actor_user_id
             FROM lock_update_schedules WHERE project_id = ?",
            [project_id.into()],
        ))
        .await?;
    let Some(row) = row else {
        return Ok(ScheduleRow::default());
    };
    Ok(ScheduleRow {
        enabled: row.try_get_by_index::<i64>(0).unwrap_or(0) != 0,
        cadence: LockUpdateCadence::parse(
            &row.try_get_by_index::<String>(1)
                .unwrap_or_else(|_| "weekly".into()),
        ),
        target: LockUpdateTarget::parse(
            &row.try_get_by_index::<String>(2)
                .unwrap_or_else(|_| "auto".into()),
        ),
        filter_inputs: row.try_get_by_index::<String>(3).unwrap_or_default(),
        auto_merge: row.try_get_by_index::<i64>(10).unwrap_or(0) != 0,
        actor_user_id: row.try_get_by_index::<Option<String>>(11).ok().flatten(),
        open_proposal_number: row
            .try_get_by_index::<Option<i64>>(4)
            .ok()
            .flatten()
            .and_then(|v| i32::try_from(v).ok()),
        last_run_at: row.try_get_by_index::<Option<i64>>(5).ok().flatten(),
        next_run_at: row.try_get_by_index::<Option<i64>>(6).ok().flatten(),
        last_status: row.try_get_by_index::<Option<String>>(7).ok().flatten(),
        last_message: row.try_get_by_index::<Option<String>>(8).ok().flatten(),
        last_proposal_number: row
            .try_get_by_index::<Option<i64>>(9)
            .ok()
            .flatten()
            .and_then(|v| i32::try_from(v).ok()),
    })
}

async fn record_run_outcome(
    db: &DatabaseConnection,
    project_id: &str,
    now: i64,
    status: &str,
    message: &str,
    open_proposal: Option<i32>,
    last_proposal: Option<i32>,
) {
    let _ = db
        .execute_raw(statement(
            "INSERT INTO lock_update_schedules
                 (project_id, last_run_at, last_status, last_message, open_proposal_number, last_proposal_number)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT(project_id) DO UPDATE SET
                 last_run_at = excluded.last_run_at,
                 last_status = excluded.last_status,
                 last_message = excluded.last_message,
                 open_proposal_number = COALESCE(excluded.open_proposal_number, lock_update_schedules.open_proposal_number),
                 last_proposal_number = COALESCE(excluded.last_proposal_number, lock_update_schedules.last_proposal_number)",
            [
                project_id.into(),
                now.into(),
                status.into(),
                message.into(),
                open_proposal.map(i64::from).into(),
                last_proposal.map(i64::from).into(),
            ],
        ))
        .await;
}

async fn active_open_proposal(
    state: &AppState,
    project_id: &ProjectId,
    default_bookmark: &str,
    candidate: Option<i32>,
) -> Option<(i32, Option<CommitId>)> {
    let number = candidate?;
    let row = proposal_rows::by_number(&state.db, project_id, number)
        .await
        .ok()??;
    if row.proposal.state == ProposalState::Open && row.proposal.to_bookmark == default_bookmark {
        let head = proposal_rows::latest_revision(&state.db, &row.proposal.id)
            .await
            .ok()
            .flatten()
            .and_then(|rev| CommitId::try_from_hex(rev.head_commit_id.as_bytes()));
        Some((number, head))
    } else {
        None
    }
}

async fn build_status(
    state: &AppState,
    viewer: &crate::server::entities::user::Model,
    project_path: &ProjectPath,
) -> ApiResult<LockUpdateStatus> {
    let Some(project_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    let can_maintain = projects::can_maintain(&state.db, &project_row.id, viewer).await?;
    let web_commits_allowed = projects::merge_rules(&state.db, &project_row)
        .await?
        .web_commits();
    let snapshot = state.registry.snapshot(project_path).await?;
    // A project without a commit has no trunk.
    let trunk = snapshot.resolve("trunk()").await.ok();
    let has_file = async |name: &str| -> ApiResult<bool> {
        let Some(commit) = &trunk else {
            return Ok(false);
        };
        let file = RepoPathBuf::from_internal_string(name).map_err(ApiError::internal)?;
        let read = snapshot.read_path(commit, &file, Some(0)).await?;
        Ok(matches!(read, PathRead::File(_)))
    };
    let has_flake_lock = has_file("flake.lock").await?;
    let has_tack_lock = has_file(".tack/pins.lock.json").await?;
    let sched = read_schedule(&state.db, project_row.id.as_str()).await?;
    let open_proposal = active_open_proposal(
        state,
        &project_row.id,
        &project_row.default_bookmark,
        sched.open_proposal_number,
    )
    .await
    .map(|(n, _)| n);
    Ok(LockUpdateStatus {
        has_flake_lock,
        has_tack_lock,
        can_maintain,
        web_commits_allowed,
        enabled: sched.enabled,
        cadence: sched.cadence,
        target: sched.target,
        filter_inputs: sched.filter_inputs,
        auto_merge: sched.auto_merge,
        open_proposal_number: open_proposal,
        last_run_at: sched.last_run_at,
        next_run_at: sched.enabled.then_some(sched.next_run_at).flatten(),
        last_status: sched.last_status,
        last_message: sched.last_message,
        last_proposal_number: sched.last_proposal_number,
    })
}

/// Reads the lockfile auto-update schedule and latest run status for a project.
#[treat::rpc(browser)]
pub async fn lock_update_status(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<LockUpdateStatus> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    build_status(state, viewer.user(), &project_path).await
}

/// Saves the per-project lockfile auto-update schedule (maintainers only).
#[treat::rpc(browser)]
pub async fn save_lock_update_schedule(
    state: &AppState,
    viewer: Extract<SignedIn>,
    input: SaveLockUpdateSchedule,
) -> ApiResult<LockUpdateStatus> {
    let project_path = access::project_path(state, &viewer.user().id, &input.path).await?;
    let Some(project_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    if !projects::can_maintain(&state.db, &project_row.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can configure lockfile update schedules.",
        ));
    }
    let filter_inputs = normalize_filter_string(&input.filter_inputs);
    let now = now_millis();
    let next_run_at = input
        .enabled
        .then(|| now.saturating_add(input.cadence.interval_millis()));
    state
        .db
        .execute_raw(statement(
            "INSERT INTO lock_update_schedules
                 (project_id, enabled, cadence, target, filter_inputs, auto_merge, actor_user_id, next_run_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(project_id) DO UPDATE SET
                 enabled = excluded.enabled,
                 cadence = excluded.cadence,
                 target = excluded.target,
                 filter_inputs = excluded.filter_inputs,
                 auto_merge = excluded.auto_merge,
                 actor_user_id = excluded.actor_user_id,
                 next_run_at = excluded.next_run_at",
            [
                project_row.id.as_str().into(),
                i64::from(input.enabled).into(),
                input.cadence.as_str().into(),
                input.target.as_str().into(),
                filter_inputs.into(),
                i64::from(input.auto_merge).into(),
                viewer.user().id.as_str().into(),
                next_run_at.into(),
            ],
        ))
        .await?;
    build_status(state, viewer.user(), &project_path).await
}

/// Checks upstream revisions right now and opens (or updates) a lockfile update proposal
/// (maintainers only).
#[treat::rpc(browser)]
pub async fn trigger_lock_update(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    target: Option<LockUpdateTarget>,
    filter_inputs: Option<String>,
) -> ApiResult<LockUpdateRunResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let Some(project_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    if !projects::can_maintain(&state.db, &project_row.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can trigger lockfile updates.",
        ));
    }
    let sched = read_schedule(&state.db, project_row.id.as_str()).await?;
    let effective_target = target.unwrap_or(sched.target);
    let effective_filter = filter_inputs
        .map(|s| normalize_filter_string(&s))
        .unwrap_or(sched.filter_inputs);
    let resolver = HttpUpstreamResolver::default_live(&state.data_dir);
    execute_lock_update(
        state,
        &viewer.user().id,
        &project_path,
        effective_target,
        &effective_filter,
        &resolver,
    )
    .await
}

/// Updates `flake.lock` as `actor`, from this server alone.
#[cfg(test)]
pub(crate) async fn update_now(
    state: &AppState,
    actor: &UserId,
    path: &ProjectPath,
) -> ApiResult<LockUpdateRunResult> {
    let resolver = HttpUpstreamResolver::default_live(&state.data_dir);
    execute_lock_update(state, actor, path, LockUpdateTarget::Flake, "", &resolver).await
}

/// Core lockfile update flow shared by manual triggers and the background scheduler.
async fn execute_lock_update(
    state: &AppState,
    actor: &UserId,
    project_path: &ProjectPath,
    target: LockUpdateTarget,
    filter_inputs: &str,
    resolver: &dyn UpstreamResolver,
) -> ApiResult<LockUpdateRunResult> {
    let Some(project_row) = projects::find_by_path(&state.db, project_path.as_str()).await? else {
        return Err(ApiError::not_found(
            shelter_proto::http::error_code::PROJECT_NOT_FOUND,
            format!("project {project_path} not found"),
        ));
    };
    if !projects::merge_rules(&state.db, &project_row)
        .await?
        .web_commits()
    {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "{project_path} requires personal SSH signatures on every change, so Shelter \
                 cannot open server-signed lockfile update proposals."
            ),
        ));
    }
    let _running = Running::start(&project_row.id)?;
    let _permit = RUNS.acquire().await.map_err(ApiError::internal)?;
    let snapshot = state.registry.snapshot(project_path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let read = async |name: &str| {
        let text = flake_lock::read_text(&snapshot, &trunk, name).await;
        text.map_err(|err| ApiError::bad_request("unreadable_file", format!("{err:#}")))
    };
    let missing = |message: &str| ApiError::bad_request("missing_lockfile", message);
    let updater = Updater {
        state,
        actor,
        consumer: &project_row.id,
    };
    let tack_lock = match target {
        LockUpdateTarget::Flake => None,
        LockUpdateTarget::Auto | LockUpdateTarget::Tack => read(".tack/pins.lock.json").await?,
    };
    let updated = if let Some(lock) = tack_lock {
        let toml = read(".tack/pins.toml").await?;
        let toml = toml.ok_or_else(|| {
            missing("This repository has no .tack/pins.toml on trunk, which says what to update.")
        })?;
        update_tack_lock(&updater, &lock, &toml, filter_inputs, resolver).await
    } else if target == LockUpdateTarget::Tack {
        return Err(missing(
            "This repository has no .tack/pins.lock.json on trunk.",
        ));
    } else if let Some(lock) = read("flake.lock").await? {
        let nix = read("flake.nix").await?;
        update_flake_lock(
            Some(&updater),
            nix.as_deref(),
            &lock,
            filter_inputs,
            resolver,
        )
        .await
    } else if target == LockUpdateTarget::Flake {
        return Err(missing("This repository has no flake.lock on trunk."));
    } else {
        return Err(missing(
            "This repository has neither .tack/pins.lock.json nor flake.lock on trunk.",
        ));
    };
    let UpdatedLock {
        file: lock_file,
        text: updated_json,
        updated,
        skipped,
        failed,
    } = updated.map_err(|e| ApiError::bad_request("lock_update_failed", format!("{e:#}")))?;

    let now = now_millis();
    if updated.is_empty() {
        let (status, msg) = if failed.is_empty() {
            let msg = if skipped.is_empty() {
                format!("All eligible inputs in {lock_file} are already up to date.")
            } else {
                format!("No updates available in {lock_file}.")
            };
            ("up_to_date", msg)
        } else {
            ("error", format!("No input in {lock_file} was updated."))
        };
        let msg = with_reasons(msg, &skipped, &failed);
        record_run_outcome(
            &state.db,
            project_row.id.as_str(),
            now,
            status,
            &msg,
            None,
            None,
        )
        .await;
        return Ok(LockUpdateRunResult {
            lock_file: lock_file.to_owned(),
            updated,
            skipped,
            failed,
            proposal_number: None,
            reused_proposal: false,
            message: msg,
        });
    }

    let status = if failed.is_empty() {
        "updated"
    } else {
        "error"
    };
    let message = format_proposal_commit_message(lock_file, &updated, &skipped, &failed);
    let edit_key = format!(
        "lock-update:{lock_file}:{}:{}",
        trunk.hex(),
        short_content_hash(&updated_json)
    );
    let file_path = RepoPathBuf::from_internal_string(lock_file)
        .map_err(|err| ApiError::internal(format!("invalid lockfile path: {err}")))?;
    let mut edit = FileEdit {
        file: file_path,
        base: trunk,
        contents: updated_json,
        more: Vec::new(),
        message,
        key: edit_key,
        updater: true,
    };

    let sched = read_schedule(&state.db, project_row.id.as_str()).await?;
    let existing = active_open_proposal(
        state,
        &project_row.id,
        &project_row.default_bookmark,
        sched.open_proposal_number,
    )
    .await;

    // The open proposal that a new one takes the place of.
    let mut replaced = None;
    let existing = match existing {
        // On top of the head, the update would undo what someone else did, unless they did the same.
        Some((number, Some(head)))
            if !matches!(
                flake_lock::read_text(&snapshot, &head, lock_file).await,
                Ok(Some(text)) if text == edit.contents
            ) && edited_by_others(state, &snapshot, &project_row.id, &head, &edit.file)
                .await? =>
        {
            if !older_than_records(&state.db, &project_row.id, &head.hex()).await? {
                return Err(ApiError::conflict(
                    "edited_by_others",
                    format!(
                        "Someone else changed {lock_file} in proposal #{number}, so it is not updated. \
                         Merge or close it to get new updates."
                    ),
                ));
            }
            // Else saving would take an equal edit of the old proposal for this one.
            edit.key.push_str(&format!(":instead-of-{number}"));
            replaced = Some(number);
            None
        }
        existing => existing,
    };

    let (saved, reused) = match existing {
        Some((number, proposal_head)) => {
            let mut proposal_edit = edit.clone();
            if let Some(head) = &proposal_head {
                proposal_edit.base = head.clone();
            }
            let save_res = file_edit::save(
                state,
                actor,
                project_path,
                proposal_edit,
                SaveTo::Proposal {
                    number,
                    to: project_row.default_bookmark.clone(),
                },
            )
            .await;
            match save_res {
                Ok(saved) => (saved, true),
                Err(err) if err.code == "no_changes" => {
                    let msg = format!(
                        "Open proposal #{number} already contains the latest {lock_file} updates."
                    );
                    let msg = with_reasons(msg, &skipped, &failed);
                    let status = if failed.is_empty() {
                        "up_to_date"
                    } else {
                        "error"
                    };
                    record_run_outcome(
                        &state.db,
                        project_row.id.as_str(),
                        now,
                        status,
                        &msg,
                        Some(number),
                        Some(number),
                    )
                    .await;
                    // A restart or an error may have kept it from merging when its checks ended.
                    if let Some(head) = &proposal_head {
                        let project = &project_row.id;
                        Box::pin(on_proposal_checks_finished(
                            state,
                            project,
                            None,
                            &head.hex(),
                        ))
                        .await;
                    }
                    return Ok(LockUpdateRunResult {
                        lock_file: lock_file.to_owned(),
                        updated,
                        skipped,
                        failed,
                        proposal_number: Some(number),
                        reused_proposal: true,
                        message: msg,
                    });
                }
                Err(err) if err.status.is_server_error() => return Err(err),
                Err(_) => {
                    // If the open proposal diverged or could not take the edit cleanly, open a fresh one.
                    let saved = file_edit::save(
                        state,
                        actor,
                        project_path,
                        edit,
                        SaveTo::NewProposal(project_row.default_bookmark.clone()),
                    )
                    .await?;
                    (saved, false)
                }
            }
        }
        None => {
            let saved = file_edit::save(
                state,
                actor,
                project_path,
                edit,
                SaveTo::NewProposal(project_row.default_bookmark.clone()),
            )
            .await?;
            (saved, false)
        }
    };

    record_proposal(&state.db, &project_row.id, &saved).await?;
    let proposal_number = saved.proposal;
    let action = if reused { "Updated" } else { "Opened" };
    let summary_msg = match proposal_number {
        Some(n) => format!(
            "{action} proposal #{n} updating {} {} in {lock_file}.",
            updated.len(),
            if updated.len() == 1 {
                "input"
            } else {
                "inputs"
            }
        ),
        None => format!("Updated {} inputs in {lock_file}.", updated.len()),
    };
    let mut summary_msg = with_reasons(summary_msg, &skipped, &failed);
    if let Some(number) = replaced {
        summary_msg.push_str(&format!(
            " Proposal #{number} {UNRECORDED}, so it stays as it is. Close it if nobody changed it."
        ));
    }
    record_run_outcome(
        &state.db,
        project_row.id.as_str(),
        now,
        status,
        &summary_msg,
        proposal_number,
        proposal_number,
    )
    .await;
    Ok(LockUpdateRunResult {
        lock_file: lock_file.to_owned(),
        updated,
        skipped,
        failed,
        proposal_number,
        reused_proposal: reused,
        message: summary_msg,
    })
}

fn format_proposal_commit_message(
    lock_file: &str,
    updated: &[UpdatedInputSummary],
    skipped: &[String],
    failed: &[String],
) -> String {
    let title = if updated.len() == 1 {
        format!("chore(nix): update {} in {lock_file}", updated[0].name)
    } else {
        format!("chore(nix): update {} inputs in {lock_file}", updated.len())
    };
    let mut body = String::new();
    body.push_str(&title);
    body.push_str("\n\nAutomated lockfile update generated by Shelter.\n\n");
    body.push_str("| Input | Source | From | To |\n");
    body.push_str("| --- | --- | --- | --- |\n");
    for item in updated {
        body.push_str(&format!(
            "| `{}` | `{}` | `{}` | `{}` |\n",
            item.name,
            item.source,
            short_rev(&item.old_rev),
            short_rev(&item.new_rev)
        ));
    }
    for (what, inputs) in [("Skipped", skipped), ("Could not check", failed)] {
        if !inputs.is_empty() {
            body.push_str(&format!("\n{what}: {}.\n", name_some(inputs)));
        }
    }
    body
}

/// Adds the inputs that a run left out to what it did.
fn with_reasons(mut message: String, skipped: &[String], failed: &[String]) -> String {
    for (what, inputs) in [("Could not check", failed), ("Skipped", skipped)] {
        if !inputs.is_empty() {
            message.push_str(&format!(" {what}: {}.", name_some(inputs)));
        }
    }
    message
}

fn name_some(inputs: &[String]) -> String {
    let named = inputs.iter().take(MAX_NAMED);
    let mut named: Vec<String> = named.map(|input| truncate_msg(input, 200)).collect();
    if inputs.len() > MAX_NAMED {
        named.push(format!("{} more", inputs.len() - MAX_NAMED));
    }
    named.join(", ")
}

fn short_rev(rev: &str) -> &str {
    rev.get(..10).unwrap_or(rev)
}

fn short_content_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(&digest[..8])
}

fn normalize_filter_string(raw: &str) -> String {
    raw.split([',', '\n', ' '])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(64)
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncate_msg(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_owned();
    }
    let mut end = max.saturating_sub(3);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

struct InputFilter {
    names: BTreeSet<String>,
    groups: BTreeSet<String>,
}

impl InputFilter {
    fn parse(raw: &str) -> Self {
        let mut names = BTreeSet::new();
        let mut groups = BTreeSet::new();
        for token in raw.split([',', '\n', ' ']).map(str::trim) {
            if token.is_empty() {
                continue;
            }
            if let Some(group) = token.strip_prefix("group:") {
                if !group.is_empty() {
                    groups.insert(group.to_owned());
                }
            } else {
                names.insert(token.to_owned());
            }
        }
        Self { names, groups }
    }

    fn is_empty(&self) -> bool {
        self.names.is_empty() && self.groups.is_empty()
    }

    fn matches(&self, name: &str, group: Option<&str>) -> bool {
        if self.is_empty() {
            return true;
        }
        if self.names.contains(name) {
            return true;
        }
        group.is_some_and(|g| self.groups.contains(g))
    }
}

/// Resolved latest commit metadata for an upstream repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedCommit {
    pub rev: String,
    pub last_modified: i64,
}

/// Abstraction over outbound upstream queries so tests remain 100% hermetic.
#[async_trait]
pub trait UpstreamResolver: Send + Sync {
    async fn resolve_github(
        &self,
        owner: &str,
        repo: &str,
        ref_name: Option<&str>,
    ) -> anyhow::Result<ResolvedCommit>;

    async fn fetch_github(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<FetchedSource>;
}

/// What a lock file needs of the files of a commit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FetchedSource {
    pub nar_hash: String,
    /// Its `flake.nix` and `flake.lock` files, by their paths.
    pub flakes: BTreeMap<String, String>,
}

struct HttpUpstreamResolver {
    client: reqwest::Client,
    api_base: String,
    codeload_base: String,
    /// For a higher rate limit. It serves the updates of every project, so it never gets anyone a
    /// repository that is private.
    github_token: Option<String>,
    /// The repositories that everyone can read.
    public: Mutex<HashSet<String>>,
    /// Where the files of a source go while they are hashed.
    spool: PathBuf,
}

impl HttpUpstreamResolver {
    fn default_live(spool: &Path) -> Self {
        let client = reqwest::Client::builder()
            .user_agent("shelter-lock-updater/0.1")
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let github_token = std::env::var("SHELTER_GITHUB_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            client,
            api_base: "https://api.github.com".to_owned(),
            codeload_base: "https://codeload.github.com".to_owned(),
            github_token,
            public: Mutex::default(),
            spool: spool.to_owned(),
        }
    }

    async fn api(&self, path: &str, token: Option<&str>) -> anyhow::Result<reqwest::Response> {
        let request = self.client.get(format!("{}/repos/{path}", self.api_base));
        let mut request = request.header("Accept", "application/vnd.github+json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        Ok(request.send().await?)
    }

    /// The token for a repository, if there is one. A private repository is an error, the same as for
    /// one that doesn't exist: whoever locks it must not learn that the server can read it.
    async fn token_for(&self, owner: &str, repo: &str) -> anyhow::Result<Option<&str>> {
        #[derive(serde::Deserialize)]
        struct Repository {
            private: bool,
        }
        let Some(token) = self.github_token.as_deref() else {
            return Ok(None);
        };
        let name = format!("{owner}/{repo}").to_lowercase();
        if self.public.lock().contains(&name) {
            return Ok(Some(token));
        }
        let response = self.api(&name, Some(token)).await;
        let response =
            response.with_context(|| format!("GitHub API request failed for {owner}/{repo}"))?;
        let mut status = response.status();
        if status.is_success() {
            let found: Repository = (response.json().await).context("invalid JSON from GitHub")?;
            if !found.private {
                self.public.lock().insert(name);
                return Ok(Some(token));
            }
            status = reqwest::StatusCode::NOT_FOUND;
        }
        bail!("GitHub API returned {status} for {owner}/{repo}")
    }
}

fn valid_github_segment(seg: &str) -> bool {
    !seg.is_empty()
        && seg.len() <= 100
        && seg != "."
        && seg != ".."
        && seg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[async_trait]
impl UpstreamResolver for HttpUpstreamResolver {
    async fn resolve_github(
        &self,
        owner: &str,
        repo: &str,
        ref_name: Option<&str>,
    ) -> anyhow::Result<ResolvedCommit> {
        ensure!(
            valid_github_segment(owner) && valid_github_segment(repo),
            "invalid GitHub repository {owner}/{repo}"
        );
        let commits = match ref_name {
            Some(r) if !r.trim().is_empty() => {
                let encoded = percent_encoding::utf8_percent_encode(
                    r.trim(),
                    percent_encoding::NON_ALPHANUMERIC,
                );
                format!("{owner}/{repo}/commits/{encoded}")
            }
            _ => format!("{owner}/{repo}/commits?per_page=1"),
        };
        let token = self.token_for(owner, repo).await?;
        let resp = (self.api(&commits, token).await)
            .with_context(|| format!("GitHub API request failed for {owner}/{repo}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GitHub API returned {status} for {owner}/{repo}");
        }
        let body: JsonValue = resp
            .json()
            .await
            .context("invalid JSON from GitHub commits API")?;
        let commit_obj = if body.is_array() {
            body.as_array()
                .and_then(|arr| arr.first())
                .context("GitHub commits list was empty")?
        } else {
            &body
        };
        let rev = commit_obj
            .get("sha")
            .and_then(JsonValue::as_str)
            .context("GitHub commit payload missing sha")?;
        ensure!(
            rev.len() == 40 && is_lower_hex(rev),
            "unexpected commit sha {rev:?} from GitHub"
        );
        let date_str = commit_obj
            .pointer("/commit/committer/date")
            .or_else(|| commit_obj.pointer("/commit/author/date"))
            .and_then(JsonValue::as_str);
        let last_modified = date_str
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .context("GitHub commit payload missing its date")?;
        Ok(ResolvedCommit {
            rev: rev.to_owned(),
            last_modified,
        })
    }

    async fn fetch_github(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<FetchedSource> {
        ensure!(
            valid_github_segment(owner)
                && valid_github_segment(repo)
                && rev.len() == 40
                && is_lower_hex(rev),
            "invalid GitHub tarball coordinates {owner}/{repo}@{rev}"
        );
        let url = format!("{}/{owner}/{repo}/tar.gz/{rev}", self.codeload_base);
        // Without the token, which only private repositories would need.
        let mut resp = (self.client.get(&url))
            .send()
            .await
            .with_context(|| format!("failed downloading tarball for {owner}/{repo}@{rev}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("codeload returned {status} for {owner}/{repo}@{rev}");
        }
        let _permit = HASHES.acquire().await?;
        let mut compressed = tokio::fs::File::from_std(tempfile::tempfile_in(&self.spool)?);
        let mut size = 0;
        while let Some(chunk) = resp.chunk().await? {
            size += chunk.len();
            ensure!(
                size <= MAX_TARBALL_DOWNLOAD,
                "tarball for {owner}/{repo}@{rev} exceeds {MAX_TARBALL_DOWNLOAD} bytes"
            );
            compressed.write_all(&chunk).await?;
        }
        compressed.flush().await?;
        let mut compressed = compressed.into_std().await;
        let spool = tempfile::tempfile_in(&self.spool)?;
        tokio::task::spawn_blocking(move || {
            compressed.rewind()?;
            Tree::from_tar_gz(compressed, spool)?.source()
        })
        .await
        .context("NAR hashing task failed")?
    }
}

/// Who updates the inputs of which project.
struct Updater<'a> {
    state: &'a AppState,
    actor: &'a UserId,
    consumer: &'a ProjectId,
}

/// Why an input that Shelter hosts stays as it is. It is the same for a project that doesn't exist
/// and for a private one, since everyone who can read the update sees it.
const NOT_AVAILABLE: &str = "not a project that this one can use";

impl Updater<'_> {
    /// The project at `path`, if the user can read it and this project may have it as an input.
    async fn target(&self, path: &str) -> anyhow::Result<Option<ProjectPath>> {
        let db = &self.state.db;
        let Some(target) = access::find(db, self.actor, path).await? else {
            return Ok(None);
        };
        let allowed =
            ci_shelter_pins::consumer_allowed_private_target(self.state, self.consumer, &target)
                .await?;
        Ok(ProjectPath::parse(&target.path).filter(|_| allowed))
    }
}

/// A lock file with updated inputs.
struct UpdatedLock {
    file: &'static str,
    text: String,
    updated: Vec<UpdatedInputSummary>,
    skipped: Vec<String>,
    failed: Vec<String>,
}

/// The commit that the Git reference `name` of an input stands for: a tag, or a bookmark by its
/// full or its short name. Without one, it is the tip of the default bookmark.
async fn newest_commit(snapshot: &Snapshot, name: Option<&str>) -> anyhow::Result<CommitId> {
    let Some(name) = name.filter(|name| !name.is_empty() && *name != "HEAD") else {
        return Ok(snapshot.resolve("trunk()").await?);
    };
    let refs = snapshot.refs();
    let (refs, name) = match name.strip_prefix("refs/tags/") {
        Some(tag) => (refs.tags, tag),
        None => (
            refs.bookmarks,
            name.strip_prefix("refs/heads/").unwrap_or(name),
        ),
    };
    let found = refs.into_iter().find(|found| found.name == name);
    let target = found
        .with_context(|| format!("there is no {name:?} any more"))?
        .target;
    RefTarget::as_normal(&target)
        .cloned()
        .with_context(|| format!("{name:?} has a conflict"))
}

/// What `.tack/pins.toml` in `text` says about the inputs. A file that Tack would refuse is an error, as
/// what it means for an input isn't known.
async fn tack_config(text: &str) -> anyhow::Result<tack::TackConfig> {
    let text = text.to_owned();
    flake_lock::background(move || {
        let (config, problems) = tack::parse_pins_toml(&text)
            .map_err(|problem| anyhow::anyhow!(".tack/pins.toml {problem}"))?;
        if let Some(problem) = problems.first() {
            bail!(".tack/pins.toml: {problem}");
        }
        Ok(config)
    })
    .await
}

/// Why the entry `pin` of a Tack lock file, which `input` declares, stays as it is; `None` if it may
/// move to another commit.
fn tack_hold(input: Option<&tack::TackInput>, pin: &JsonValue) -> Option<String> {
    let Some(input) = input else {
        return Some("not declared in .tack/pins.toml".to_owned());
    };
    input
        .hold()
        .or_else(|| pin.as_object().and_then(unmovable).map(str::to_owned))
}

/// What the entry `pin` of a Tack lock file has that a new commit alone doesn't give.
fn unmovable(pin: &JsonMap<String, JsonValue>) -> Option<&'static str> {
    let set = |name: &str| pin.get(name).and_then(JsonValue::as_bool) == Some(true);
    if pin.contains_key("patched") {
        Some("has patches")
    } else if set("submodules") {
        Some("has submodules")
    } else if set("lfs") {
        Some("uses Git LFS")
    } else {
        None
    }
}

enum TackUpdate {
    Done {
        /// With the new commit.
        pin: JsonMap<String, JsonValue>,
        new_rev: String,
        source: String,
    },
    Current,
    Skipped(String),
}

/// Updates eligible inputs in `.tack/pins.lock.json` (GitHub inputs + same-instance Shelter
/// projects). It leaves those alone for which `tack update` does more ([`tack_hold`]).
async fn update_tack_lock(
    updater: &Updater<'_>,
    lock_text: &str,
    pins_toml: &str,
    filter_raw: &str,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<UpdatedLock> {
    let mut root: JsonValue =
        serde_json::from_str(lock_text).context("invalid .tack/pins.lock.json")?;
    let Some(obj) = root.as_object_mut() else {
        bail!(".tack/pins.lock.json must be a JSON object");
    };
    let filter = InputFilter::parse(filter_raw);
    let config = tack_config(pins_toml).await?;
    let inputs: HashMap<&str, &tack::TackInput> = (config.inputs.iter())
        .map(|input| (input.name.as_str(), input))
        .collect();
    let omitted: HashSet<&str> = config.omit_inputs.iter().map(String::as_str).collect();

    let mut keys: Vec<String> = obj
        .keys()
        .filter(|key| !key.starts_with('$') && !omitted.contains(key.as_str()))
        .filter(|key| {
            let input = inputs.get(key.as_str());
            filter.matches(key, input.and_then(|input| input.group.as_deref()))
        })
        .cloned()
        .collect();
    let more = keys.len().saturating_sub(MAX_CHECKED_PER_RUN);
    keys.truncate(MAX_CHECKED_PER_RUN);
    let started = tokio::time::Instant::now();
    let mut updated = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();

    for key in keys {
        if updated.len() >= MAX_UPDATES_PER_RUN || started.elapsed() >= MAX_RUN {
            skipped.push(format!("{key} (run limit)"));
            continue;
        }
        let input = inputs.get(key.as_str()).copied();
        let done = match (tack_hold(input, &obj[&key]), input, obj[&key].as_object()) {
            (None, Some(input), Some(pin)) => {
                update_tack_pin(updater, input, &config.shorturls, pin, resolver).await
            }
            (hold, ..) => Ok(TackUpdate::Skipped(
                hold.unwrap_or_else(|| "not an entry of Tack".to_owned()),
            )),
        };
        match done {
            Ok(TackUpdate::Done {
                pin,
                new_rev,
                source,
            }) => {
                let old_rev = obj[&key].get("rev").and_then(JsonValue::as_str);
                updated.push(UpdatedInputSummary {
                    old_rev: old_rev.unwrap_or_default().to_owned(),
                    name: key.clone(),
                    new_rev,
                    source,
                });
                obj.insert(key, pin.into());
            }
            Ok(TackUpdate::Current) => {}
            Ok(TackUpdate::Skipped(reason)) => skipped.push(format!("{key} ({reason})")),
            Err(err) => failed.push(format!("{key} ({err:#})")),
        }
    }

    if more > 0 {
        skipped.push(format!("{more} more (run limit)"));
    }
    Ok(UpdatedLock {
        file: ".tack/pins.lock.json",
        text: if updated.is_empty() {
            lock_text.to_owned()
        } else {
            flake_lock::pretty(&root)?
        },
        updated,
        skipped,
        failed,
    })
}

/// Looks for the newest commit of the entry `pin`, which `input` declares and nothing holds.
async fn update_tack_pin(
    updater: &Updater<'_>,
    input: &tack::TackInput,
    shorturls: &[tack::TackKeyValue],
    pin: &JsonMap<String, JsonValue>,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<TackUpdate> {
    let skipped = |reason: &str| Ok(TackUpdate::Skipped(reason.to_owned()));
    let text = |name: &str| pin.get(name).and_then(JsonValue::as_str);
    let Some(url) = input.url.as_deref() else {
        return skipped("has no URL");
    };
    let url = match tack::expand_shorturl(url, shorturls) {
        Ok(url) => url,
        Err(problem) => return Ok(TackUpdate::Skipped(problem)),
    };
    let declared = DeclaredSource::parse(&url);
    if declared.pinned {
        return skipped("pinned rev");
    }
    let current = text("rev").unwrap_or_default();
    // An entry of an older URL is Tack's to replace, with what else depends on it.
    const MOVED: &str = "its URL changed since `tack update`";
    match text("type").unwrap_or_default() {
        "github" => {
            let (Some(owner), Some(repo)) = (text("owner"), text("repo")) else {
                return skipped("no repository");
            };
            if text("host").is_some_and(|host| host != "github.com") {
                return skipped("GitHub Enterprise");
            }
            let same = declared.github.as_ref().is_some_and(|(of, name)| {
                of.eq_ignore_ascii_case(owner) && name.eq_ignore_ascii_case(repo)
            });
            if !same {
                return skipped(MOVED);
            }
            let reference = declared.reference.as_deref().or(text("ref"));
            let newest = resolver.resolve_github(owner, repo, reference).await?;
            if newest.rev == current {
                return Ok(TackUpdate::Current);
            }
            let source = resolver.fetch_github(owner, repo, &newest.rev).await?;
            let mut pin = pin.clone();
            move_tack_pin(
                &mut pin,
                &newest.rev,
                &source.nar_hash,
                newest.last_modified,
            )?;
            Ok(TackUpdate::Done {
                pin,
                new_rev: newest.rev,
                source: format!("github:{owner}/{repo}"),
            })
        }
        "git" => {
            let state = updater.state;
            let origin = &state.auth_runtime.origin;
            let locked = text("url").and_then(|url| tack::shelter_project_from_url(url, origin));
            let Some(project) = locked else {
                return skipped("external git");
            };
            if tack::shelter_project_from_url(&url, origin).as_ref() != Some(&project) {
                return skipped(MOVED);
            }
            let Some(target) = updater.target(&project).await? else {
                return skipped(NOT_AVAILABLE);
            };
            let snapshot = state.registry.snapshot(&target).await?;
            let reference = declared.reference.as_deref().or(text("ref"));
            let newest = newest_commit(&snapshot, reference).await?;
            if newest.hex() == current {
                return Ok(TackUpdate::Current);
            }
            let meta = ShelterCommit::at(&snapshot, newest).await?.meta;
            let mut pin = pin.clone();
            set_tack_pin(&mut pin, &meta)?;
            Ok(TackUpdate::Done {
                pin,
                new_rev: meta.rev,
                source: format!("shelter:{project}"),
            })
        }
        other => skipped(other),
    }
}

/// Moves an entry of a Tack lock file to another commit of the same project.
pub(crate) fn set_tack_pin(
    pin: &mut JsonMap<String, JsonValue>,
    meta: &ShelterCommitLockMeta,
) -> anyhow::Result<()> {
    move_tack_pin(pin, &meta.rev, &meta.nar_hash, meta.last_modified)
}

/// Moves `pin` to the commit `rev`, without what Tack recorded about the old one.
fn move_tack_pin(
    pin: &mut JsonMap<String, JsonValue>,
    rev: &str,
    nar_hash: &str,
    last_modified: i64,
) -> anyhow::Result<()> {
    if let Some(reason) = unmovable(pin) {
        bail!("only `tack update` can move an input that {reason}");
    }
    pin.insert("rev".into(), rev.into());
    pin.insert("narHash".into(), nar_hash.into());
    pin.insert("lastModified".into(), last_modified.into());
    for of_old in ["signedBy", "tag", "version", "archive"] {
        pin.remove(of_old);
    }
    Ok(())
}

/// Maximum commit ancestors walked when computing `revCount` for Shelter `flake.lock` entries.
const MAX_REV_COUNT_WALK: u64 = 100_000;
const MAX_REV_COUNT_CACHE: usize = 4096;

/// Lock metadata computed for a specific commit of a Shelter-hosted Git repository, matching the
/// fields Nix writes to `flake.lock` (`narHash`, `lastModified`, `rev`, `revCount`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ShelterCommitLockMeta {
    pub rev: String,
    pub nar_hash: String,
    pub last_modified: i64,
    pub rev_count: Option<u64>,
}

/// The `revCount` of commits, which never changes, by project and commit.
static REV_COUNTS: LazyLock<Mutex<HashMap<(ProjectId, String), u64>>> =
    LazyLock::new(Default::default);

/// The number of commits in the history of `commit`; `None` if it is over [`MAX_REV_COUNT_WALK`], or
/// takes too long to count.
async fn rev_count(snapshot: &Snapshot, commit: &CommitId) -> anyhow::Result<Option<u64>> {
    let key = (proposal_rows::project_id(snapshot.project()), commit.hex());
    if let Some(&count) = REV_COUNTS.lock().get(&key) {
        return Ok(Some(count));
    }
    let count = snapshot.rev_count(commit, MAX_REV_COUNT_WALK).await?;
    if let Some(count) = count {
        let mut counts = REV_COUNTS.lock();
        if counts.len() >= MAX_REV_COUNT_CACHE {
            counts.clear();
        }
        counts.insert(key, count);
    }
    Ok(count)
}

/// A commit of a Shelter project that lock files are to name.
pub(crate) struct ShelterCommit<'a> {
    snapshot: &'a Snapshot,
    id: CommitId,
    pub meta: ShelterCommitLockMeta,
}

impl<'a> ShelterCommit<'a> {
    /// Computes what a lock file has of the commit `id`.
    pub(crate) async fn at(snapshot: &'a Snapshot, id: CommitId) -> anyhow::Result<Self> {
        let commit = snapshot.commit(&id).await?;
        let _permit = HASHES.acquire().await?;
        let archive = snapshot.archive(&id, "src").await?;
        let spool = tempfile::tempfile_in(snapshot.project().storage.local_dir())?;
        let hash = move || Tree::from_tar_gz(&archive.bytes[..], spool)?.nar_hash();
        let nar_hash = tokio::task::spawn_blocking(hash)
            .await
            .context("NAR hashing task failed")??;
        let meta = ShelterCommitLockMeta {
            rev: id.hex(),
            nar_hash,
            last_modified: commit.committer.timestamp.timestamp.0.div_euclid(1000),
            rev_count: rev_count(snapshot, &id).await?,
        };
        Ok(Self { snapshot, id, meta })
    }

    /// Updates the input at `path` of the lock file `tree`, which is of this project, to the commit,
    /// with everything below it.
    ///
    /// `overrides` has the inputs of the `flake.nix` beside the lock file, and `landed` the bookmark
    /// that the commit is on, if that may not be the default one.
    pub(crate) async fn lock(
        &self,
        state: &AppState,
        tree: &mut LockTree,
        path: &[String],
        overrides: Option<&Declarations>,
        landed: Option<&str>,
    ) -> anyhow::Result<()> {
        let input = tree.input(path)?;
        let text = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
        ensure!(
            text("rev").is_none(),
            "flake.nix names the commit of {:?} itself",
            path.join("/")
        );
        // Nix adds what it found to the reference that flake.nix has.
        let mut locked = match text("type") {
            Some("git") => input.original.clone(),
            _ => input.locked.clone(),
        };
        if text("ref").is_none() {
            let bookmark = landed.unwrap_or_else(|| self.snapshot.trunk());
            locked.insert("ref".into(), format!("refs/heads/{bookmark}").into());
        }
        set_locked(&mut locked, &self.meta);
        let dir = flake_lock::flake_dir(input.original, &state.auth_runtime.origin);
        let flake = if input.flake {
            let files = FlakeFiles::Commit(self.snapshot, &self.id);
            Some(FlakeSource::load(&files, &dir).await?)
        } else {
            None
        };
        tree.relock(path, locked, flake.as_ref(), overrides)
    }
}

/// Sets what a `git` input of `flake.lock` has of its commit.
fn set_locked(locked: &mut JsonMap<String, JsonValue>, meta: &ShelterCommitLockMeta) {
    locked.insert("rev".into(), meta.rev.clone().into());
    locked.insert("narHash".into(), meta.nar_hash.clone().into());
    locked.insert("lastModified".into(), meta.last_modified.into());
    // Nix refuses a count that is wrong, and does without one.
    let shallow = locked.get("shallow").and_then(JsonValue::as_bool) == Some(true);
    match meta.rev_count.filter(|_| !shallow) {
        Some(count) => locked.insert("revCount".into(), count.into()),
        None => locked.remove("revCount"),
    };
}

/// The inputs that the `flake.nix` in `text` declares; `None` if it can't be read without evaluating
/// it, so that the lock file has to tell what they follow.
pub(crate) async fn overrides(text: Option<&str>) -> Option<Declarations> {
    let text = text?.to_owned();
    flake_lock::background(move || flake_lock::declarations(&text))
        .await
        .ok()
}

/// Updates eligible GitHub and same-instance Shelter (`git+https`) inputs in `flake.lock` with
/// everything below them: the inputs of the flake itself, and nested ones (`api/core`) that the
/// filter names.
async fn update_flake_lock(
    updater: Option<&Updater<'_>>,
    nix: Option<&str>,
    lock_text: &str,
    filter_raw: &str,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<UpdatedLock> {
    let mut text = lock_text.to_owned();
    let read = text.clone();
    let tree = flake_lock::background(move || LockTree::parse(&read)).await;
    let mut tree = tree.context("invalid flake.lock")?;
    let overrides = overrides(nix).await;
    let filter = InputFilter::parse(filter_raw);
    let direct = tree.roots().filter(|name| filter.matches(name, None));
    let mut paths: Vec<Vec<String>> = direct.map(|name| vec![name.clone()]).collect();
    paths.extend(
        (filter.names.iter())
            .filter(|name| name.contains('/'))
            .map(|name| name.split('/').map(str::to_owned).collect())
            .filter(|path: &Vec<String>| tree.input(path).is_ok()),
    );
    let mut updated = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    let more = paths.len().saturating_sub(MAX_CHECKED_PER_RUN);
    paths.truncate(MAX_CHECKED_PER_RUN);
    let started = tokio::time::Instant::now();
    for path in paths {
        let name = path.join("/");
        if updated.len() >= MAX_UPDATES_PER_RUN || started.elapsed() >= MAX_RUN {
            skipped.push(format!("{name} (run limit)"));
            continue;
        }
        let done = update_flake_input(updater, &tree, &path, overrides.as_ref(), resolver).await;
        let done = match done {
            Ok(InputUpdate::Done(summary, next)) => {
                // An update that the rest of the file can't have fails here, and the input stays as
                // it is.
                let written = flake_lock::background(move || {
                    let text = next.text()?;
                    Ok((LockTree::parse(&text)?, text))
                });
                written.await.map(|written| Some((summary, written)))
            }
            Ok(InputUpdate::Current) => Ok(None),
            Ok(InputUpdate::Skipped(reason)) => {
                skipped.push(format!("{name} ({reason})"));
                Ok(None)
            }
            Err(err) => Err(err),
        };
        match done {
            Ok(Some((summary, (next, new)))) => {
                updated.push(summary);
                (tree, text) = (next, new);
            }
            Ok(None) => {}
            Err(err) => failed.push(format!("{name} ({err:#})")),
        }
    }
    if more > 0 {
        skipped.push(format!("{more} more (run limit)"));
    }
    Ok(UpdatedLock {
        file: "flake.lock",
        text,
        updated,
        skipped,
        failed,
    })
}

enum InputUpdate {
    /// With the whole file after the update.
    Done(UpdatedInputSummary, LockTree),
    Current,
    Skipped(String),
}

/// Updates the input at `path` of `tree` to the newest commit of its reference.
async fn update_flake_input(
    updater: Option<&Updater<'_>>,
    tree: &LockTree,
    path: &[String],
    overrides: Option<&Declarations>,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<InputUpdate> {
    let skipped = |reason: &str| Ok(InputUpdate::Skipped(reason.to_owned()));
    let input = tree.input(path)?;
    let original = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
    let locked = |name: &str| input.locked.get(name).and_then(JsonValue::as_str);
    if original("rev").is_some() {
        return skipped("pinned rev");
    }
    let name = path.join("/");
    let old_rev = locked("rev").unwrap_or_default().to_owned();
    match original("type").unwrap_or_default() {
        "git" => {
            let Some(updater) = updater else {
                return skipped("git");
            };
            let state = updater.state;
            let url = original("url").unwrap_or_default();
            let origin = &state.auth_runtime.origin;
            let Some(project) = shelter_proto::pins::match_shelter_git_url(url, origin) else {
                return skipped("external git");
            };
            let Some(target) = updater.target(&project).await? else {
                return skipped(NOT_AVAILABLE);
            };
            let snapshot = state.registry.snapshot(&target).await?;
            let newest = newest_commit(&snapshot, original("ref")).await?;
            if newest.hex() == old_rev {
                return Ok(InputUpdate::Current);
            }
            let commit = ShelterCommit::at(&snapshot, newest).await?;
            let mut next = tree.clone();
            let locked = commit.lock(state, &mut next, path, overrides, None);
            locked.await?;
            let summary = UpdatedInputSummary {
                name,
                old_rev,
                new_rev: commit.meta.rev,
                source: format!("shelter:{project}"),
            };
            Ok(InputUpdate::Done(summary, next))
        }
        "github" => {
            let (Some(owner), Some(repo)) = (original("owner"), original("repo")) else {
                return skipped("no repository");
            };
            if original("host").is_some_and(|host| host != "github.com") {
                return skipped("GitHub Enterprise");
            }
            let resolved = resolver
                .resolve_github(owner, repo, original("ref"))
                .await?;
            if resolved.rev == old_rev {
                return Ok(InputUpdate::Current);
            }
            let source = resolver.fetch_github(owner, repo, &resolved.rev).await?;
            let mut new = input.original.clone();
            new.remove("ref");
            new.insert("rev".into(), resolved.rev.clone().into());
            new.insert("narHash".into(), source.nar_hash.into());
            new.insert("lastModified".into(), resolved.last_modified.into());
            let flake = if input.flake {
                let dir = original("dir").unwrap_or_default();
                let files = FlakeFiles::Known(&source.flakes);
                Some(FlakeSource::load(&files, dir).await?)
            } else {
                None
            };
            let source = format!("github:{owner}/{repo}");
            let mut next = tree.clone();
            next.relock(path, new, flake.as_ref(), overrides)?;
            let summary = UpdatedInputSummary {
                name,
                old_rev,
                new_rev: resolved.rev,
                source,
            };
            Ok(InputUpdate::Done(summary, next))
        }
        // Which commit it is depends on the registry of the person who updates it.
        "indirect" => skipped("a registry input; give it a URL in flake.nix"),
        kind => skipped(kind),
    }
}

/// What the URL of a Tack input says about its commit.
#[derive(Debug, Default, PartialEq, Eq)]
struct DeclaredSource {
    /// The owner and the name of a `github:` one.
    github: Option<(String, String)>,
    reference: Option<String>,
    /// The URL names the commit itself.
    pinned: bool,
}

impl DeclaredSource {
    fn parse(url: &str) -> Self {
        let mut declared = Self::default();
        let url = url.split('#').next().unwrap_or(url);
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        if let Some(path) = path.strip_prefix("github:") {
            let mut parts = path.splitn(3, '/');
            if let (Some(owner), Some(repo)) = (parts.next(), parts.next()) {
                declared.github = Some((owner.to_owned(), repo.to_owned()));
            }
            let reference = parts.next().map(str::trim);
            declared.reference = reference
                .filter(|reference| !reference.is_empty())
                .map(str::to_owned);
        }
        for (key, value) in query.split('&').filter_map(|pair| pair.split_once('=')) {
            match key {
                "rev" if !value.is_empty() => declared.pinned = true,
                "ref" if !value.is_empty() => declared.reference = Some(value.to_owned()),
                _ => {}
            }
        }
        declared.pinned |= (declared.reference.as_ref())
            .is_some_and(|reference| reference.len() == 40 && is_lower_hex(reference));
        declared
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust canonical Nix NAR SHA-256 hasher over gzip-compressed tarballs.
// ---------------------------------------------------------------------------

enum NarNode {
    /// Its contents are in the spool of the [`Tree`].
    File {
        executable: bool,
        offset: u64,
        len: u64,
    },
    Symlink(Vec<u8>),
    Directory(BTreeMap<Vec<u8>, NarNode>),
}

impl NarNode {
    fn insert(&mut self, components: &[&[u8]], leaf: NarNode) -> anyhow::Result<()> {
        let Some((&first, rest)) = components.split_first() else {
            return Ok(());
        };
        let NarNode::Directory(entries) = self else {
            bail!("tarball path collides with non-directory entry");
        };
        if rest.is_empty() {
            match (entries.get_mut(first), leaf) {
                (Some(NarNode::Directory(_)), NarNode::Directory(_)) => {}
                (_, node) => {
                    entries.insert(first.to_vec(), node);
                }
            }
            return Ok(());
        }
        let child = entries
            .entry(first.to_vec())
            .or_insert_with(|| NarNode::Directory(BTreeMap::new()));
        child.insert(rest, leaf)
    }
}

/// The files of a tarball without its single top-level directory, as Nix's `fetchTree` unpacks it.
/// A NAR has them in another order, so their contents wait in a file: a source tree can take more
/// memory than there is for it.
struct Tree {
    root: NarNode,
    spool: File,
}

impl Tree {
    /// Reads a `.tar.gz` archive. `spool` is an empty file. Blocks.
    fn from_tar_gz(compressed: impl Read, spool: File) -> anyhow::Result<Self> {
        Self::from_tar(Gunzip::new(compressed, MAX_UNCOMPRESSED_TAR), spool)
    }

    fn from_tar(tar: impl Read, spool: File) -> anyhow::Result<Self> {
        let mut archive = tar::Archive::new(tar);
        let mut root = NarNode::Directory(BTreeMap::new());
        let mut contents = BufWriter::new(&spool);
        let mut offset = 0;
        let mut count = 0usize;

        for entry in archive.entries().context("invalid tar stream")? {
            let mut entry = entry.context("corrupt tar entry")?;
            let kind = entry.header().entry_type();
            if matches!(
                kind,
                EntryType::XGlobalHeader
                    | EntryType::XHeader
                    | EntryType::GNULongName
                    | EntryType::GNULongLink
            ) {
                continue;
            }
            count += 1;
            ensure!(
                count <= MAX_NAR_ENTRIES,
                "tarball has more than {MAX_NAR_ENTRIES} entries"
            );
            let raw_path = entry.path_bytes().into_owned();
            let parts = strip_top_level_components(&raw_path);
            if parts.is_empty() {
                continue;
            }
            ensure!(
                parts.len() <= MAX_NAR_DEPTH,
                "tarball has folders more than {MAX_NAR_DEPTH} deep"
            );
            match kind {
                EntryType::Directory => {
                    root.insert(&parts, NarNode::Directory(BTreeMap::new()))?;
                }
                EntryType::Regular | EntryType::Continuous => {
                    let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
                    let len = std::io::copy(&mut entry, &mut contents)
                        .context("failed reading tar entry")?;
                    let file = NarNode::File {
                        executable,
                        offset,
                        len,
                    };
                    offset += len;
                    root.insert(&parts, file)?;
                }
                EntryType::Symlink => {
                    let target = entry
                        .link_name_bytes()
                        .context("symlink tar entry missing target")?;
                    root.insert(&parts, NarNode::Symlink(target.into_owned()))?;
                }
                _ => {}
            }
        }
        contents.flush()?;
        drop(contents);
        Ok(Self { root, spool })
    }

    /// The hash of the tree with the flakes in it.
    fn source(&self) -> anyhow::Result<FetchedSource> {
        Ok(FetchedSource {
            nar_hash: self.nar_hash()?,
            flakes: self.flakes()?,
        })
    }

    /// The canonical SRI hash of the tree's NAR (`sha256-...`).
    fn nar_hash(&self) -> anyhow::Result<String> {
        let mut hasher = Sha256::new();
        nar_str(&mut hasher, b"nix-archive-1");
        self.hash(&mut hasher, &self.root)?;
        Ok(format!("sha256-{}", BASE64.encode(hasher.finalize())))
    }

    fn hash(&self, hasher: &mut Sha256, node: &NarNode) -> anyhow::Result<()> {
        nar_str(hasher, b"(");
        nar_str(hasher, b"type");
        match node {
            &NarNode::File {
                executable,
                mut offset,
                len,
            } => {
                nar_str(hasher, b"regular");
                if executable {
                    nar_str(hasher, b"executable");
                    nar_str(hasher, b"");
                }
                nar_str(hasher, b"contents");
                hasher.update(len.to_le_bytes());
                let mut chunk = [0; 16 << 10];
                let end = offset + len;
                while offset < end {
                    let size = chunk.len().min(usize::try_from(end - offset)?);
                    self.spool.read_exact_at(&mut chunk[..size], offset)?;
                    hasher.update(&chunk[..size]);
                    offset += size as u64;
                }
                nar_pad(hasher, len);
            }
            NarNode::Symlink(target) => {
                nar_str(hasher, b"symlink");
                nar_str(hasher, b"target");
                nar_str(hasher, target);
            }
            NarNode::Directory(entries) => {
                nar_str(hasher, b"directory");
                for (name, child) in entries {
                    nar_str(hasher, b"entry");
                    nar_str(hasher, b"(");
                    nar_str(hasher, b"name");
                    nar_str(hasher, name);
                    nar_str(hasher, b"node");
                    self.hash(hasher, child)?;
                    nar_str(hasher, b")");
                }
            }
        }
        nar_str(hasher, b")");
        Ok(())
    }

    /// The `flake.nix` and `flake.lock` files, by their paths.
    fn flakes(&self) -> anyhow::Result<BTreeMap<String, String>> {
        let mut flakes = BTreeMap::new();
        // The ones closest to the root count, so breadth first.
        let mut left = VecDeque::from([(String::new(), &self.root)]);
        while let Some((path, node)) = left.pop_front() {
            match *node {
                NarNode::Directory(ref entries) => {
                    for (name, child) in entries {
                        let Ok(name) = std::str::from_utf8(name) else {
                            continue;
                        };
                        let flake = matches!(name, "flake.nix" | "flake.lock");
                        if flake || matches!(child, NarNode::Directory(_)) {
                            let separator = if path.is_empty() { "" } else { "/" };
                            left.push_back((format!("{path}{separator}{name}"), child));
                        }
                    }
                }
                NarNode::File { offset, len, .. }
                    if len <= flake_lock::MAX_FILE as u64 && flakes.len() < MAX_FLAKE_FILES =>
                {
                    let mut bytes = vec![0; usize::try_from(len)?];
                    self.spool.read_exact_at(&mut bytes, offset)?;
                    if let Ok(text) = String::from_utf8(bytes) {
                        flakes.insert(path, text);
                    }
                }
                NarNode::File { .. } | NarNode::Symlink(_) => {}
            }
        }
        Ok(flakes)
    }
}

/// Decompresses a gzip stream of at most `left` bytes.
struct Gunzip<R> {
    input: R,
    inflate: zlib_rs::Inflate,
    buffer: Vec<u8>,
    /// What is left to decompress of `buffer`.
    unread: std::ops::Range<usize>,
    left: usize,
    ended: bool,
}

impl<R: Read> Gunzip<R> {
    fn new(input: R, limit: usize) -> Self {
        Self {
            input,
            inflate: zlib_rs::Inflate::new(true, 16 + 15),
            buffer: vec![0; 64 << 10],
            unread: 0..0,
            left: limit,
            ended: false,
        }
    }
}

impl<R: Read> Read for Gunzip<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Error;
        while !self.ended && !out.is_empty() {
            let mut at_end = false;
            if self.unread.is_empty() {
                self.unread = 0..self.input.read(&mut self.buffer)?;
                at_end = self.unread.is_empty();
            }
            let before = (self.inflate.total_in(), self.inflate.total_out());
            let input = &self.buffer[self.unread.clone()];
            let status = (self.inflate)
                .decompress(input, out, zlib_rs::InflateFlush::NoFlush)
                .map_err(|err| Error::other(format!("gzip decompression failed: {err:?}")))?;
            self.unread.start += (self.inflate.total_in() - before.0) as usize;
            let produced = (self.inflate.total_out() - before.1) as usize;
            self.ended = status == zlib_rs::Status::StreamEnd;
            self.left = (self.left.checked_sub(produced))
                .ok_or_else(|| Error::other("the decompressed tarball is too large"))?;
            if produced > 0 {
                return Ok(produced);
            }
            if at_end && !self.ended {
                return Err(Error::other("truncated gzip stream"));
            }
        }
        Ok(0)
    }
}

fn strip_top_level_components(raw_path: &[u8]) -> Vec<&[u8]> {
    let parts: Vec<&[u8]> = raw_path
        .split(|&b| b == b'/')
        .filter(|seg| !seg.is_empty() && *seg != b".")
        .collect();
    if parts.len() <= 1 || parts.iter().any(|seg| *seg == b"..") {
        return Vec::new();
    }
    // Skip GitHub's `pax_global_header` if a tar encoder emitted it as a regular file.
    if parts[0] == b"pax_global_header" {
        return Vec::new();
    }
    parts[1..].to_vec()
}

fn nar_str(hasher: &mut Sha256, data: &[u8]) {
    hasher.update((data.len() as u64).to_le_bytes());
    hasher.update(data);
    nar_pad(hasher, data.len() as u64);
}

fn nar_pad(hasher: &mut Sha256, len: u64) {
    hasher.update(&[0u8; 8][..(len.wrapping_neg() % 8) as usize]);
}

const IMPACT_START_MARKER: &str = "<!-- shelter-lock-impact:start -->";
const IMPACT_END_MARKER: &str = "<!-- shelter-lock-impact:end -->";

fn format_signed_bytes(delta: i64) -> String {
    let sign = if delta >= 0 { "+" } else { "-" };
    let abs = delta.unsigned_abs() as f64;
    if abs >= (1024.0 * 1024.0) {
        format!("{sign}{:.1} MiB", abs / (1024.0 * 1024.0))
    } else if abs >= 1024.0 {
        format!("{sign}{:.1} KiB", abs / 1024.0)
    } else {
        format!("{sign}{} B", delta.unsigned_abs())
    }
}

/// Renders a Markdown impact summary from [`ProposalNixImpact`] for the proposals that Shelter
/// writes. Without an impact, it is one that only some readers of the project may see.
fn format_impact_markdown(impact: Option<&ProposalNixImpact>, checks_passed: bool) -> String {
    let mut out = String::new();
    out.push_str(IMPACT_START_MARKER);
    out.push_str("\n### Nix Impact Summary\n\n");
    out.push_str(&format!(
        "- **Checks:** {}\n",
        if checks_passed { "passed" } else { "failed" }
    ));
    let Some(impact) = impact else {
        out.push_str(
            "- It depends on private inputs, so its details are only on the Nix impact card, for \
             those who can read them.\n",
        );
        out.push_str(IMPACT_END_MARKER);
        return out;
    };

    // Closure diffs & package version changes across changed outputs.
    let mut closure_lines = Vec::new();
    let mut pkg_changes = Vec::new();
    if let Some(changes) = &impact.output_changes {
        let rebuilt = changes.len();
        out.push_str(&format!("- **Changed outputs:** {rebuilt}\n"));
        for change in changes {
            if let Some(diff) = &change.closure_diff {
                closure_lines.push(format!(
                    "`{}.{}`: {} ({} paths)",
                    change.system.as_deref().unwrap_or("any"),
                    change.name,
                    format_signed_bytes(diff.size_delta),
                    if diff.path_count_delta >= 0 {
                        format!("+{}", diff.path_count_delta)
                    } else {
                        diff.path_count_delta.to_string()
                    }
                ));
                for pkg in &diff.changed {
                    let from = pkg.from_versions.join(", ");
                    let to = pkg.to_versions.join(", ");
                    if !from.is_empty() && !to.is_empty() && from != to {
                        pkg_changes.push(format!("`{}` {from} → {to}", pkg.name));
                    }
                }
            }
        }
    }
    if !closure_lines.is_empty() {
        out.push_str(&format!(
            "- **Closure delta:** {}\n",
            closure_lines
                .into_iter()
                .take(6)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    pkg_changes.sort();
    pkg_changes.dedup();
    if !pkg_changes.is_empty() {
        out.push_str(&format!(
            "- **Upgraded packages:** {}\n",
            pkg_changes
                .into_iter()
                .take(12)
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    if let Some(cost) = &impact.eval_cost {
        let mut parts = Vec::new();
        if let (Some(b), Some(a)) = (cost.before.duration_ms, cost.after.duration_ms) {
            parts.push(format!(
                "time {:.2}s → {:.2}s",
                b as f64 / 1000.0,
                a as f64 / 1000.0
            ));
        }
        parts.push(format!(
            "allocated {} → {}",
            format_signed_bytes(cost.before.allocated_bytes),
            format_signed_bytes(cost.after.allocated_bytes)
        ));
        out.push_str(&format!("- **Eval cost:** {}\n", parts.join(", ")));
    }

    let added_cves: usize = impact.cve_diffs.iter().map(|d| d.added.len()).sum();
    let resolved_cves: usize = impact.cve_diffs.iter().map(|d| d.removed.len()).sum();
    if added_cves > 0 || resolved_cves > 0 {
        out.push_str(&format!(
            "- **CVEs:** +{added_cves} introduced, -{resolved_cves} resolved\n"
        ));
    } else if impact.cve_scanned {
        out.push_str("- **CVEs:** 0 new vulnerabilities introduced\n");
    }
    // What CI doesn't build stays unknown, whatever the rest brings.
    if !impact.cve_scanned {
        out.push_str("- **CVEs:** not scanned completely");
        if let Some(note) = &impact.cve_note {
            out.push_str(": ");
            out.push_str(note);
        }
        out.push('\n');
    }

    if impact.head_eval_errors > 0 {
        out.push_str(&format!(
            "- **Evaluation errors:** {}\n",
            impact.head_eval_errors
        ));
    }
    if !impact.nixos_diffs.is_empty() {
        let hosts: Vec<&str> = impact.nixos_diffs.iter().map(|h| h.host.as_str()).collect();
        out.push_str(&format!(
            "- **NixOS hosts affected:** {}\n",
            hosts.join(", ")
        ));
    }

    out.push_str(IMPACT_END_MARKER);
    out
}

/// Inserts or replaces the generated Nix impact summary block in a proposal body idempotently.
pub(crate) fn upsert_impact_section(body: &str, section: &str) -> String {
    if let (Some(start), Some(end)) = (body.find(IMPACT_START_MARKER), body.find(IMPACT_END_MARKER))
        && end >= start
    {
        let before = body[..start].trim_end();
        let after = body[end + IMPACT_END_MARKER.len()..].trim_start();
        let mut combined = String::new();
        if !before.is_empty() {
            combined.push_str(before);
            combined.push_str("\n\n");
        }
        combined.push_str(section);
        if !after.is_empty() {
            combined.push_str("\n\n");
            combined.push_str(after);
        }
        return combined;
    }
    let trimmed = body.trim_end();
    if trimmed.is_empty() {
        section.to_owned()
    } else {
        format!("{trimmed}\n\n{section}")
    }
}

/// Call this whenever a check or an evaluation of the commit `commit_id` ended, whatever its result:
/// `proposal_id` is the proposal of a check, or `None` for an evaluation.
///
/// A run of the updater that finds nothing new calls it too, for the proposal that is still open.
///
/// Once all of them ended, a proposal that Shelter wrote to update or clean up inputs gets a summary
/// of their impact in its text, and an update is merged if the project wants that (see the module
/// documentation).
pub(crate) async fn on_proposal_checks_finished(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: Option<&str>,
    commit_id: &str,
) {
    if let Err(err) = checks_finished(state, project_id, proposal_id, commit_id).await {
        tracing::warn!(project = %project_id, commit = commit_id, "the checks of a lockfile update ended, but its proposal could not be updated: {err}");
    }
}

/// The checks of a commit, once none of them is left to run.
struct Finished {
    /// There is a check, and each of them passed.
    passed: bool,
    /// The evaluation of the commit passed, and its result is there.
    evaluated: bool,
}

/// The results of the checks of `commit`, by the rule of the merge gate, and of its newest evaluation
/// for each system; `None` while one of them is queued or runs.
async fn finished_checks(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: &ProposalId,
    commit: &str,
) -> Result<Option<Finished>, DbErr> {
    #[derive(FromQueryResult)]
    struct Newest {
        status: String,
        evaluated: bool,
    }
    let local = state.ci.is_some();
    let checks = recorded_run(&state.db, proposal_id.as_str(), commit, local).await?;
    let checks = checks.map(|run| run.status);
    if matches!(checks, Some(CheckStatus::Queued | CheckStatus::Running)) {
        return Ok(None);
    }
    let jobs = Newest::find_by_statement(statement(
        "SELECT status, manifest IS NOT NULL AS evaluated FROM sandbox_jobs WHERE id IN (
             SELECT max(id) FROM sandbox_jobs
             WHERE project_id = ?1 AND commit_id = ?2 AND kind = 'eval' AND effects_ready = 0 GROUP BY target_system
         )",
        [project_id.as_str().into(), commit.into()],
    ))
    .all(&state.db)
    .await?;
    if (jobs.iter()).any(|job| matches!(&*job.status, "queued" | "running")) {
        return Ok(None);
    }
    let evaluated = |job: &Newest| job.status == "passed" && job.evaluated;
    Ok(Some(Finished {
        passed: checks == Some(CheckStatus::Passed),
        evaluated: !jobs.is_empty() && jobs.iter().all(evaluated),
    }))
}

/// Whether the checks of the head `commit` of the project's first proposal passed; `None` while the
/// merge of lockfile updates would wait for them.
#[cfg(test)]
pub(crate) async fn finished_checks_passed(
    state: &AppState,
    project_id: &ProjectId,
    commit: &str,
) -> Option<bool> {
    let row = proposal_rows::by_number(&state.db, project_id, 1).await;
    let proposal = row.unwrap().unwrap().proposal.id;
    let finished = finished_checks(state, project_id, &proposal, commit).await;
    finished.unwrap().map(|finished| finished.passed)
}

async fn checks_finished(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: Option<&str>,
    commit_id: &str,
) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Found {
        id: ProposalId,
        number: i32,
        author_id: UserId,
        path: String,
    }
    // Only a proposal whose head the commit still is.
    let found = Found::find_by_statement(statement(
        "SELECT q.id, w.scoped_id AS number, q.author_id, p.path
         FROM proposals q JOIN work_items w ON w.id = q.work_item_id
         JOIN projects p ON p.id = w.project_id
         JOIN proposal_revisions r ON r.proposal_id = q.id AND r.version =
             (SELECT max(version) FROM proposal_revisions WHERE proposal_id = q.id)
         WHERE w.project_id = ?1 AND q.state = 'open' AND r.head_commit_id = ?2
         AND (?3 IS NULL OR q.id = ?3)
         AND (q.id IN (SELECT proposal_id FROM lock_update_proposals) OR w.scoped_id =
             (SELECT open_proposal_number FROM lock_update_schedules WHERE project_id = ?1))
         LIMIT 1",
        [
            project_id.as_str().into(),
            commit_id.into(),
            proposal_id.map(str::to_owned).into(),
        ],
    ))
    .one(&state.db)
    .await?;
    let Some(proposal) = found else {
        return Ok(());
    };
    let Some(finished) = finished_checks(state, project_id, &proposal.id, commit_id).await? else {
        return Ok(());
    };
    let Some(path) = ProjectPath::parse(&proposal.path) else {
        return Ok(());
    };
    let impact = proposal_nix_impact_inner(state, &proposal.author_id, path.as_str(), commit_id);
    let impact = impact.await?;
    // Whoever can read the project reads the text, so it can't say more than each of them may know.
    let mut public = impact.output_hidden.is_none();
    for commit in std::iter::once(&impact.head_commit).chain(&impact.base_commit) {
        public = public
            && OutputAudience::of(state, project_id, commit)
                .await?
                .is_every_reader(state)
                .await?;
    }
    let section = format_impact_markdown(public.then_some(&impact), finished.passed);
    if write_impact(&state.db, &proposal.id, &section).await? {
        state.live.touch(path.as_str()).await;
    }

    let schedule = read_schedule(&state.db, project_id.as_str()).await?;
    if !schedule.auto_merge
        || schedule.open_proposal_number != Some(proposal.number)
        || !finished.passed
    {
        return Ok(());
    }
    let number = proposal.number;
    let refusal = match merge_refusal(state, &path, project_id, &finished, &impact).await? {
        Some(refusal) => refusal,
        None => match auto_merge(state, &schedule, &path, project_id, number, commit_id).await {
            Ok(()) => {
                tracing::info!(project = %path, proposal = number, "merged a lockfile update");
                return Ok(());
            }
            Err(err) => err.message,
        },
    };
    tracing::info!(project = %path, proposal = number, "a lockfile update waits for a person: {refusal}");
    let message = format!("Proposal #{number} was not merged automatically: {refusal}");
    state
        .db
        .execute_raw(statement(
            "UPDATE lock_update_schedules SET last_message = ? WHERE project_id = ?",
            [
                truncate_msg(&message, 300).into(),
                project_id.as_str().into(),
            ],
        ))
        .await?;
    Ok(())
}

/// Puts the summary `section` into the text of a proposal, which someone may be editing. Returns
/// whether the text changed.
async fn write_impact(
    db: &DatabaseConnection,
    proposal_id: &ProposalId,
    section: &str,
) -> ApiResult<bool> {
    for _ in 0..5 {
        let found = proposal::Entity::find_by_id(proposal_id.clone())
            .one(db)
            .await?;
        let Some(body) = found.map(|row| row.body) else {
            return Ok(false);
        };
        let new = upsert_impact_section(&body, section);
        if new == body {
            return Ok(false);
        }
        let written = db
            .execute_raw(statement(
                "UPDATE proposals SET body = ?, updated_at = ? WHERE id = ? AND body = ?",
                [
                    new.into(),
                    chrono::Utc::now().into(),
                    proposal_id.as_str().into(),
                    body.into(),
                ],
            ))
            .await?;
        if written.rows_affected() > 0 {
            return Ok(true);
        }
    }
    Err(ApiError::conflict(
        "stale_state",
        "the text of the proposal kept changing",
    ))
}

/// Why the update at the head of `impact`, whose checks passed, needs a person; `None` if it can
/// merge without one.
async fn merge_refusal(
    state: &AppState,
    path: &ProjectPath,
    project_id: &ProjectId,
    finished: &Finished,
    impact: &ProposalNixImpact,
) -> ApiResult<Option<String>> {
    let refusal = |reason: &str| Ok(Some(reason.to_owned()));
    // Without the output, what the evaluation found isn't known here.
    if !finished.evaluated || impact.output_hidden.is_some() {
        return refusal("its flake was not evaluated");
    }
    if impact.head_eval_errors > 0 {
        return refusal("some of its outputs don't evaluate");
    }
    // The setting promises this much: hosts and other outputs that CI doesn't build aren't scanned.
    if !impact.cve_built_scanned {
        let note = impact.cve_note.as_deref();
        return Ok(Some(format!(
            "its packages were not scanned for vulnerabilities: {}",
            note.unwrap_or("nothing was compared")
        )));
    }
    let added: usize = impact.cve_diffs.iter().map(|diff| diff.added.len()).sum();
    if added > 0 {
        return Ok(Some(format!("it brings {added} new vulnerabilities")));
    }
    let snapshot = state.registry.snapshot(path).await?;
    if !only_updates(state, &snapshot, project_id, &impact.head_commit).await? {
        if older_than_records(&state.db, project_id, &impact.head_commit).await? {
            return Ok(Some(format!("it {UNRECORDED}")));
        }
        return refusal("someone else added a commit to it");
    }
    Ok(moves_held_pin(&snapshot, impact).await?)
}

/// Why the changes of the Tack lock file in `impact` need `tack update`, by the settings of the
/// proposal and by those that trunk has now ([`tack_hold`]).
async fn moves_held_pin(
    snapshot: &Snapshot,
    impact: &ProposalNixImpact,
) -> ApiResult<Option<String>> {
    let unreadable =
        |err: anyhow::Error| ApiError::bad_request("unreadable_file", format!("{err:#}"));
    let head = snapshot.resolve(&impact.head_commit).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let base = match &impact.base_commit {
        Some(base) => snapshot.resolve(base).await?,
        None => trunk.clone(),
    };
    let read = async |commit: &CommitId, name: &str| {
        let text = flake_lock::read_text(snapshot, commit, name).await;
        text.map_err(unreadable)
    };
    let entries = async |commit: &CommitId| -> ApiResult<JsonMap<String, JsonValue>> {
        let text = read(commit, ".tack/pins.lock.json").await?;
        let Some(text) = text else {
            return Ok(JsonMap::new());
        };
        serde_json::from_str(&text).map_err(|err| unreadable(err.into()))
    };
    let (before, after) = (entries(&base).await?, entries(&head).await?);
    let moved: Vec<&String> = (before.keys().chain(after.keys()))
        .filter(|name| before.get(*name) != after.get(*name))
        .collect();
    if moved.is_empty() {
        return Ok(None);
    }
    for commit in [&trunk, &head] {
        let toml = read(commit, ".tack/pins.toml").await?.unwrap_or_default();
        let config = match tack_config(&toml).await {
            Ok(config) => config,
            Err(err) => return Ok(Some(format!("{err:#}"))),
        };
        for name in &moved {
            let input = config.inputs.iter().find(|input| input.name == **name);
            for pin in [&before, &after]
                .into_iter()
                .filter_map(|all| all.get(*name))
            {
                if let Some(reason) = tack_hold(input, pin) {
                    return Ok(Some(format!("it moves the input {name}: {reason}")));
                }
            }
        }
    }
    Ok(None)
}

/// The commits that a merge of `head` would land, each with whether someone else than the updater
/// wrote it; `None` if they are more than [`MAX_AUTO_MERGE_COMMITS`].
async fn landing(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &str,
) -> ApiResult<Option<Vec<(CommitId, bool)>>> {
    let landing = format!("trunk()..commit_id({head})");
    let landing = snapshot
        .evaluate(&landing, 0, MAX_AUTO_MERGE_COMMITS + 1)
        .await?;
    if landing.items.len() > MAX_AUTO_MERGE_COMMITS {
        return Ok(None);
    }
    let ids: Vec<String> = landing.items.iter().map(|commit| commit.id.hex()).collect();
    let foreign = state
        .db
        .query_all_raw(statement(
            "SELECT landing.value FROM json_each(?2) landing WHERE landing.value NOT IN
                 (SELECT commit_id FROM lock_update_commits WHERE project_id = ?1)",
            [
                project_id.as_str().into(),
                serde_json::json!(ids).to_string().into(),
            ],
        ))
        .await?;
    let foreign: HashSet<String> = foreign
        .iter()
        .map(|row| row.try_get_by_index(0))
        .collect::<Result<_, DbErr>>()?;
    let commits = landing.items.into_iter().map(|commit| {
        let foreign = foreign.contains(&commit.id.hex());
        (commit.id, foreign)
    });
    Ok(Some(commits.collect()))
}

/// Whether someone else than the updater changed `file` in the proposal with this `head`, or may have.
async fn edited_by_others(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &CommitId,
    file: &RepoPath,
) -> ApiResult<bool> {
    let Some(commits) = landing(state, snapshot, project_id, &head.hex()).await? else {
        return Ok(true);
    };
    for (commit, _) in commits.iter().filter(|(_, foreign)| *foreign) {
        let before = snapshot.read_parents_path(commit, file, None).await?;
        if snapshot.read_path(commit, file, None).await? != before {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What is true of a proposal that is [`older_than_records`].
const UNRECORDED: &str = "is from before Shelter recorded which commits its updater wrote";

/// Whether the proposal with this `head` is from before there was `lock_update_commits`: none of its
/// revisions is in there, though the updater opened it. So nobody knows who wrote its commits.
async fn older_than_records(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    head: &str,
) -> Result<bool, DbErr> {
    let recorded = db.query_one_raw(statement(
        "SELECT 1 FROM proposal_revisions h
         JOIN proposal_revisions r ON r.proposal_id = h.proposal_id
         JOIN lock_update_commits c ON c.commit_id = r.head_commit_id AND c.project_id = ?1
         WHERE h.head_commit_id = ?2 LIMIT 1",
        [project_id.as_str().into(), head.into()],
    ));
    Ok(recorded.await?.is_none())
}

/// Whether the updater wrote every commit that a merge of `head` would land.
pub(crate) async fn only_updates(
    state: &AppState,
    snapshot: &Snapshot,
    project_id: &ProjectId,
    head: &str,
) -> ApiResult<bool> {
    let landing = landing(state, snapshot, project_id, head).await?;
    Ok(landing.is_some_and(|all| !all.is_empty() && all.iter().all(|(_, foreign)| !foreign)))
}

/// Merges proposal `#number` at `head` as the maintainer who saved the schedule.
async fn auto_merge(
    state: &AppState,
    schedule: &ScheduleRow,
    path: &ProjectPath,
    project_id: &ProjectId,
    number: i32,
    head: &str,
) -> ApiResult<()> {
    let actor = schedule.actor_user_id.as_deref();
    let actor = actor
        .and_then(|id| id.parse::<UserId>().ok())
        .ok_or_else(|| ApiError::forbidden("the schedule has no maintainer"))?;
    let actor = crate::server::auth::active_user(state, &actor).await?;
    if !projects::can_maintain(&state.db, project_id, &actor).await? {
        return Err(ApiError::forbidden(
            "the user who saved the schedule doesn't maintain the project any more",
        ));
    }
    let mut request = merge::MergeRequest::default();
    request.head_commit_id = head.to_owned();
    request.groups = Some(1);
    request.strategy = Some(ProposalMergeStrategy::Rebase);
    request.close_issues = Some(true);
    merge::merge(state, &actor, path, number, request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::{create_project, update};

    struct StubResolver {
        commits: BTreeMap<(String, String), ResolvedCommit>,
        hashes: BTreeMap<(String, String, String), String>,
        flakes: BTreeMap<String, String>,
    }

    #[async_trait]
    impl UpstreamResolver for StubResolver {
        async fn resolve_github(
            &self,
            owner: &str,
            repo: &str,
            _ref_name: Option<&str>,
        ) -> anyhow::Result<ResolvedCommit> {
            self.commits
                .get(&(owner.to_owned(), repo.to_owned()))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing stub for {owner}/{repo}"))
        }

        async fn fetch_github(
            &self,
            owner: &str,
            repo: &str,
            rev: &str,
        ) -> anyhow::Result<FetchedSource> {
            let hash = (self.hashes)
                .get(&(owner.to_owned(), repo.to_owned(), rev.to_owned()))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing hash stub for {owner}/{repo}@{rev}"))?;
            Ok(FetchedSource {
                nar_hash: hash,
                flakes: self.flakes.clone(),
            })
        }
    }

    fn tree(tar: &[u8]) -> anyhow::Result<Tree> {
        Tree::from_tar(tar, tempfile::tempfile().unwrap())
    }

    #[test]
    fn nar_hash_matches_canonical_nix_nar_encoding() {
        let mut tar = tar::Builder::new(Vec::new());
        let mut add_file = |path: &str, mode: u32, data: &[u8]| {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(mode);
            h.set_cksum();
            tar.append_data(&mut h, path, data).unwrap();
        };
        add_file("repo-abc/b.txt", 0o644, b"hello\n");
        add_file("repo-abc/a/run.sh", 0o755, b"#!/bin/sh\n");
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(EntryType::Symlink);
        link.set_size(0);
        link.set_mode(0o777);
        tar.append_link(&mut link, "repo-abc/link", "b.txt")
            .unwrap();
        let tar_bytes = tar.into_inner().unwrap();

        let hash = tree(&tar_bytes).unwrap().nar_hash().unwrap();
        // Exact SRI hash verified with `nix hash path --sri` on the same directory tree.
        assert_eq!(hash, "sha256-39TOmR6tz2lwYeOYF0CMlhcxq/Mh1n88WOhp451g0iA=");
        // Reordering entries in the tar produces the exact same canonical NAR hash.
        let mut tar2 = tar::Builder::new(Vec::new());
        let mut link2 = tar::Header::new_gnu();
        link2.set_entry_type(EntryType::Symlink);
        link2.set_size(0);
        link2.set_mode(0o777);
        tar2.append_link(&mut link2, "different-prefix/link", "b.txt")
            .unwrap();
        let mut h1 = tar::Header::new_gnu();
        h1.set_size(10);
        h1.set_mode(0o755);
        h1.set_cksum();
        tar2.append_data(&mut h1, "different-prefix/a/run.sh", &b"#!/bin/sh\n"[..])
            .unwrap();
        let mut h2 = tar::Header::new_gnu();
        h2.set_size(6);
        h2.set_mode(0o644);
        h2.set_cksum();
        tar2.append_data(&mut h2, "different-prefix/b.txt", &b"hello\n"[..])
            .unwrap();
        let hash2 = tree(&tar2.into_inner().unwrap()).unwrap();
        let hash2 = hash2.nar_hash().unwrap();
        assert_eq!(hash, hash2);
    }

    #[tokio::test]
    async fn updates_flake_lock_and_respects_pinned_rev_and_filter() {
        let lock = r#"{
  "nodes": {
    "nixpkgs": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-oldoldoldoldoldoldoldoldoldoldoldoldoldoldo=",
        "owner": "NixOS",
        "repo": "nixpkgs",
        "rev": "1111111111111111111111111111111111111111",
        "type": "github"
      },
      "original": { "owner": "NixOS", "ref": "nixpkgs-unstable", "repo": "nixpkgs", "type": "github" }
    },
    "pinned": {
      "locked": {
        "lastModified": 1700000000,
        "narHash": "sha256-pinpinpinpinpinpinpinpinpinpinpinpinpinpinp=",
        "owner": "acme",
        "repo": "pinned",
        "rev": "2222222222222222222222222222222222222222",
        "type": "github"
      },
      "original": { "owner": "acme", "repo": "pinned", "rev": "2222222222222222222222222222222222222222", "type": "github" }
    },
    "root": {
      "inputs": { "nixpkgs": "nixpkgs", "pinned": "pinned" }
    }
  },
  "root": "root",
  "version": 7
}"#;
        // What the updated input brings.
        let dependency = r#"{
  "nodes": {
    "lib": {
      "locked": { "owner": "o", "repo": "lib", "rev": "3333333333333333333333333333333333333333", "type": "github" },
      "original": { "owner": "o", "repo": "lib", "type": "github" }
    },
    "root": { "inputs": { "lib": "lib" } }
  },
  "root": "root",
  "version": 7
}"#;
        let new_rev = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned();
        let new_hash = "sha256-newnewnewnewnewnewnewnewnewnewnewnewnewnewn=".to_owned();
        let resolver = StubResolver {
            commits: [(
                ("NixOS".into(), "nixpkgs".into()),
                ResolvedCommit {
                    rev: new_rev.clone(),
                    last_modified: 1700009999,
                },
            )]
            .into_iter()
            .collect(),
            hashes: [(
                ("NixOS".into(), "nixpkgs".into(), new_rev.clone()),
                new_hash.clone(),
            )]
            .into_iter()
            .collect(),
            flakes: [
                (
                    "flake.nix".to_owned(),
                    "{ inputs.lib.url = \"github:o/lib\"; outputs = _: { }; }".to_owned(),
                ),
                ("flake.lock".to_owned(), dependency.to_owned()),
            ]
            .into(),
        };

        let done = update_flake_lock(None, None, lock, "", &resolver)
            .await
            .unwrap();
        let UpdatedLock {
            text: out,
            updated,
            skipped,
            ..
        } = done;
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].name, "nixpkgs");
        assert_eq!(updated[0].new_rev, new_rev);
        assert!(skipped.iter().any(|s| s.contains("pinned")));
        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["nodes"]["nixpkgs"]["locked"]["rev"], new_rev);
        assert_eq!(parsed["nodes"]["nixpkgs"]["locked"]["narHash"], new_hash);
        assert_eq!(parsed["nodes"]["nixpkgs"]["inputs"]["lib"], "lib");
        assert_eq!(
            parsed["nodes"]["lib"]["locked"]["rev"],
            "3333333333333333333333333333333333333333"
        );
        assert_eq!(
            parsed["nodes"]["pinned"]["locked"]["rev"],
            "2222222222222222222222222222222222222222"
        );
    }

    #[tokio::test]
    async fn scheduled_and_manual_lock_updates_open_then_reuse_proposal() {
        let f = ProjectFixture::new("alice/monorepo").await;
        // Also create a second Shelter project referenced by Tack.
        create_project(&f.app, "alice/lib").await;
        crate::tests::set_owner(&f.state, "alice/lib", &f.alice).await;
        let lib_path = ProjectPath::parse("alice/lib").unwrap();
        let lib_proj = f.state.registry.get(&lib_path).await.unwrap();
        let mut lib_objs = Objects::new();
        let lib_c1 = lib_objs.commit_files(1, &[], "lib v1", &[("default.nix", "{ v = 1; }\n")]);
        let lib_c2 =
            lib_objs.commit_files(2, &[&lib_c1], "lib v2", &[("default.nix", "{ v = 2; }\n")]);
        {
            use prost::Message as _;
            let req = crate::tests::push_request(
                lib_objs.finish(),
                vec![update("main", None, Some(&lib_c2))],
            );
            let reply = crate::tests::send_as(
                &f.app,
                "POST",
                &format!("{}/push", crate::tests::project_uri("alice/lib")),
                Some(&f.alice.bearer()),
                req.encode_to_vec(),
            )
            .await;
            assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
        }
        assert_ne!(lib_proj.id, f.project().await.id);

        let origin = f.state.auth_runtime.origin.trim_end_matches('/');
        let pins_toml = format!(
            "[shorturls]\nshelter = \"git+{origin}/{{path}}.git\"\n\n\
             [inputs.lib]\nurl = \"shelter:alice/lib\"\ngroup = \"internal\"\n\n\
             [inputs.nixpkgs]\nurl = \"github:NixOS/nixpkgs/nixpkgs-unstable\"\ngroup = \"core\"\n"
        );
        let pins_lock = format!(
            r#"{{
  "$declared": {{
    "lib": "shelter:alice/lib",
    "nixpkgs": "github:NixOS/nixpkgs/nixpkgs-unstable"
  }},
  "lib": {{
    "type": "git",
    "url": "{origin}/alice/lib.git",
    "ref": "refs/heads/main",
    "rev": "{}",
    "narHash": "sha256-0000000000000000000000000000000000000000000=",
    "lastModified": 1700000000
  }},
  "nixpkgs": {{
    "type": "github",
    "owner": "NixOS",
    "repo": "nixpkgs",
    "rev": "1111111111111111111111111111111111111111",
    "narHash": "sha256-1111111111111111111111111111111111111111111=",
    "lastModified": 1700000000
  }}
}}"#,
            hex::encode(lib_c1)
        );
        let mut objs = Objects::new();
        let tack_dir = objs.tree(&[
            ("pins.lock.json", pins_lock.as_bytes()),
            ("pins.toml", pins_toml.as_bytes()),
        ]);
        let root = objs.tree_entries(&[("40000", ".tack", &tack_dir)]);
        let c1 = objs.commit(1, &[], &root, "init");
        f.push(objs, vec![update("main", None, Some(&c1))]).await;

        let rev1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned();
        let rev2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_owned();
        let resolver1 = Arc::new(StubResolver {
            commits: [(
                ("NixOS".into(), "nixpkgs".into()),
                ResolvedCommit {
                    rev: rev1.clone(),
                    last_modified: 1700001000,
                },
            )]
            .into_iter()
            .collect(),
            hashes: [(
                ("NixOS".into(), "nixpkgs".into(), rev1.clone()),
                "sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=".into(),
            )]
            .into_iter()
            .collect(),
            flakes: BTreeMap::new(),
        });

        let project_path = ProjectPath::parse("alice/monorepo").unwrap();
        let first = execute_lock_update(
            &f.state,
            &f.alice.id,
            &project_path,
            LockUpdateTarget::Auto,
            "",
            resolver1.as_ref(),
        )
        .await
        .unwrap();
        assert_eq!(first.lock_file, ".tack/pins.lock.json");
        assert_eq!(
            first.updated.len(),
            2,
            "both shelter:alice/lib and nixpkgs should update"
        );
        let prop_num = first.proposal_number.expect("should open proposal");
        assert!(!first.reused_proposal);

        // Now schedule a due run with an even newer nixpkgs rev and verify it updates the SAME
        // open proposal in place instead of opening a duplicate.
        let project_row = projects::find_by_path(&f.state.db, "alice/monorepo")
            .await
            .unwrap()
            .unwrap();
        let now = now_millis();
        f.state
            .db
            .execute_raw(statement(
                "UPDATE lock_update_schedules
                 SET enabled = 1, cadence = 'daily', target = 'tack',
                     actor_user_id = ?, next_run_at = ?
                 WHERE project_id = ?",
                [
                    f.alice.id.as_str().into(),
                    (now - 1000).into(),
                    project_row.id.as_str().into(),
                ],
            ))
            .await
            .unwrap();

        let resolver2 = Arc::new(StubResolver {
            commits: [(
                ("NixOS".into(), "nixpkgs".into()),
                ResolvedCommit {
                    rev: rev2.clone(),
                    last_modified: 1700002000,
                },
            )]
            .into_iter()
            .collect(),
            hashes: [(
                ("NixOS".into(), "nixpkgs".into(), rev2.clone()),
                "sha256-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb=".into(),
            )]
            .into_iter()
            .collect(),
            flakes: BTreeMap::new(),
        });
        let ran = run_due_schedules_with(&f.state, now, resolver2)
            .await
            .unwrap();
        assert_eq!(ran, 1);

        let sched = read_schedule(&f.state.db, project_row.id.as_str())
            .await
            .unwrap();
        assert_eq!(sched.open_proposal_number, Some(prop_num));
        assert_eq!(sched.last_proposal_number, Some(prop_num));
        assert_eq!(sched.last_status.as_deref(), Some("updated"));
        assert!(sched.next_run_at.unwrap() > now);
    }

    /// A `flake.lock` with the input `api` at the commit `rev` of the project at `path`.
    fn pinning(origin: &str, path: &str, rev: &str) -> String {
        let json = serde_json::json!({
            "version": 7,
            "root": "root",
            "nodes": {
                "root": { "inputs": { "api": "api" } },
                "api": {
                    "locked": {
                        "type": "git", "url": format!("{origin}/{path}.git"), "rev": rev,
                        "ref": "refs/heads/main", "revCount": 1, "lastModified": 1,
                        "narHash": "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=",
                    },
                    "original": { "type": "git", "url": format!("{origin}/{path}.git") },
                },
            },
        });
        json.to_string()
    }

    const NIX: &str = "{ outputs = _: { }; }\n";

    /// Pushes a commit of `files` on `parent` to `bookmark` of the project at `path` as `user`.
    async fn push(
        f: &ProjectFixture,
        user: &crate::tests::TestUser,
        path: &str,
        (seed, parent): (u8, Option<&bytes::Bytes>),
        files: &[(&str, &str)],
        bookmark: &str,
        old: Option<&bytes::Bytes>,
    ) -> bytes::Bytes {
        let mut objects = Objects::new();
        let parents: Vec<&bytes::Bytes> = parent.into_iter().collect();
        let commit = objects.commit_files(seed, &parents, "c", files);
        let request = crate::tests::push_request(
            objects.finish(),
            vec![update(bookmark, old, Some(&commit))],
        );
        let uri = format!("{}/push", crate::tests::project_uri(path));
        let body = prost::Message::encode_to_vec(&request);
        let reply = crate::tests::send_as(&f.app, "POST", &uri, Some(&user.bearer()), body).await;
        let response: shelter_proto::pb::PushResponse = prost::Message::decode(reply.body).unwrap();
        assert!(response.accepted, "{response:?}");
        commit
    }

    #[tokio::test]
    async fn flake_lock_updates_follow_shelter_projects_that_the_project_may_use() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/api").await;
        crate::tests::set_owner(&f.state, "alice/api", &f.alice).await;
        let c1 = push(
            &f,
            &f.alice,
            "alice/api",
            (1, None),
            &[("flake.nix", NIX)],
            "main",
            None,
        )
        .await;
        let files = [("flake.nix", NIX), ("a", "")];
        let c2 = push(
            &f,
            &f.alice,
            "alice/api",
            (2, Some(&c1)),
            &files,
            "main",
            Some(&c1),
        )
        .await;

        let origin = f.state.auth_runtime.origin.clone();
        let lock = pinning(&origin, "alice/api", &hex::encode(&c1));
        let web = rows_id(&f).await;
        let updater = Updater {
            state: &f.state,
            actor: &f.alice.user.id,
            consumer: &web,
        };
        let resolver = StubResolver {
            commits: Default::default(),
            hashes: Default::default(),
            flakes: Default::default(),
        };
        let run = async |lock: &str| {
            update_flake_lock(Some(&updater), Some(NIX), lock, "", &resolver)
                .await
                .unwrap()
        };
        let done = run(&lock).await;
        assert_eq!(done.updated.len(), 1, "{:?}", done.skipped);
        assert_eq!(done.updated[0].new_rev, hex::encode(&c2));
        assert_eq!(done.updated[0].source, "shelter:alice/api");
        let parsed: JsonValue = serde_json::from_str(&done.text).unwrap();
        let locked = &parsed["nodes"]["api"]["locked"];
        assert_eq!(locked["revCount"], 2);
        assert_eq!(locked["ref"], "refs/heads/main");
        assert_eq!(locked["lastModified"], crate::tests::objects::COMMIT_TIME);
        // The count is kept for the next time.
        let api = projects::find_by_path(&f.state.db, "alice/api")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            REV_COUNTS.lock().get(&(api.id.clone(), hex::encode(&c2))),
            Some(&2)
        );

        // Without a grant, a private project looks like one that doesn't exist, even for its owner.
        let mut private = sea_orm::IntoActiveModel::into_active_model(api.clone());
        private.visibility = sea_orm::Set(crate::server::enums::ProjectVisibility::Private);
        sea_orm::ActiveModelTrait::update(private, &f.state.db)
            .await
            .unwrap();
        let refused = run(&lock).await;
        let missing = run(&pinning(&origin, "alice/nope", &hex::encode(&c1))).await;
        assert_eq!(refused.updated, []);
        assert_eq!(refused.text, lock);
        assert_eq!(refused.skipped, missing.skipped);
        ci_shelter_pins::grant_input_access(&f.state, &api.id, &web, &f.alice.user.id)
            .await
            .unwrap();
        assert_eq!(run(&lock).await.updated.len(), 1);
    }

    async fn rows_id(f: &ProjectFixture) -> ProjectId {
        proposal_rows::project_id(&*f.project().await)
    }

    #[test]
    fn a_count_that_is_not_known_leaves_the_lock_file() {
        let lock = pinning("https://x.example", "a/b", &"1".repeat(40));
        let mut tree = LockTree::parse(&lock).unwrap();
        let mut locked = tree.input(&["api".to_owned()]).unwrap().locked.clone();
        assert!(locked.contains_key("revCount"));
        let meta = |rev_count| ShelterCommitLockMeta {
            rev: "2".repeat(40),
            nar_hash: "sha256-x".into(),
            last_modified: 5,
            rev_count,
        };
        set_locked(&mut locked, &meta(None));
        assert!(!locked.contains_key("revCount"));
        set_locked(&mut locked, &meta(Some(7)));
        assert_eq!(locked["revCount"], 7);
        locked.insert("shallow".into(), true.into());
        set_locked(&mut locked, &meta(Some(7)));
        assert!(!locked.contains_key("revCount"));
        let source = FlakeSource::default();
        tree.relock(&["api".to_owned()], locked, Some(&source), None)
            .unwrap();
        tree.text().unwrap();
    }

    /// Records a job of `kind` for `commit` that ended with `status`.
    async fn job(
        f: &ProjectFixture,
        kind: &str,
        commit: &str,
        proposal: Option<&str>,
        status: &str,
    ) {
        let id = rows_id(f).await;
        let manifest = r#"{"outputs":[],"nixosSummaries":[]}"#;
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, proposal_id, commit_id,
                     target_system, status, manifest)
                 VALUES (?1, ?2, ?2 || ?3 || ?5, ?4, ?3, 'x86_64-linux', ?5,
                     CASE WHEN ?2 = 'eval' AND ?5 = 'passed' THEN ?6 END)",
                [
                    id.as_str().into(),
                    kind.into(),
                    commit.into(),
                    proposal.map(str::to_owned).into(),
                    status.into(),
                    manifest.into(),
                ],
            ))
            .await
            .unwrap();
    }

    /// The impact of a commit that is known to be harmless.
    fn harmless(commit: &str) -> ProposalNixImpact {
        ProposalNixImpact {
            base_commit: None,
            head_commit: commit.to_owned(),
            has_nix: true,
            lock_diffs: vec![],
            output_changes: None,
            head_eval_errors: 0,
            eval_cost: None,
            cve_diffs: vec![],
            cve_scanned: true,
            cve_built_scanned: true,
            cve_note: None,
            nixos_diffs: vec![],
            evaluating: false,
            output_hidden: None,
        }
    }

    /// Knows every repository, and counts how often it is asked.
    #[derive(Default)]
    struct CountingResolver(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl UpstreamResolver for CountingResolver {
        async fn resolve_github(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<ResolvedCommit> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(ResolvedCommit {
                rev: "1".repeat(40),
                last_modified: 1,
            })
        }

        async fn fetch_github(&self, _: &str, _: &str, _: &str) -> anyhow::Result<FetchedSource> {
            bail!("nothing changed")
        }
    }

    #[tokio::test]
    async fn a_tack_lock_with_many_inputs_is_checked_in_part() {
        let f = ProjectFixture::new("alice/tack-many").await;
        let id = rows_id(&f).await;
        let updater = Updater {
            state: &f.state,
            actor: &f.alice.user.id,
            consumer: &id,
        };
        let rev = "1".repeat(40);
        let count = 20_000;
        let entries: Vec<String> = (0..count)
            .map(|at| {
                format!(r#""a{at}":{{"type":"github","owner":"o","repo":"r","rev":"{rev}"}}"#)
            })
            .collect();
        let lock = format!("{{{}}}", entries.join(","));
        // Each URL would expand to 8 kB.
        let inputs: String = (0..count)
            .map(|at| format!("[inputs.a{at}]\nurl = \"s:o\"\n"))
            .collect();
        let toml = format!(
            "[shorturls]\ns = \"github:o/r/{}{{path}}\"\n{inputs}",
            "x".repeat(8_000)
        );
        let resolver = CountingResolver::default();
        let started = std::time::Instant::now();
        let done = update_tack_lock(&updater, &lock, &toml, "", &resolver)
            .await
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(resolver.0.into_inner(), MAX_CHECKED_PER_RUN);
        let more = count - MAX_CHECKED_PER_RUN;
        assert_eq!(done.skipped, [format!("{more} more (run limit)")]);
        assert_eq!(done.updated, []);
    }

    /// Knows a new commit of every repository but `o/gone`.
    struct NewCommits;

    #[async_trait]
    impl UpstreamResolver for NewCommits {
        async fn resolve_github(
            &self,
            _: &str,
            repo: &str,
            _: Option<&str>,
        ) -> anyhow::Result<ResolvedCommit> {
            ensure!(repo != "gone", "GitHub API returned 502 Bad Gateway");
            Ok(ResolvedCommit {
                rev: "2".repeat(40),
                last_modified: 2,
            })
        }

        async fn fetch_github(&self, _: &str, _: &str, _: &str) -> anyhow::Result<FetchedSource> {
            Ok(FetchedSource {
                nar_hash: "sha256-new".into(),
                flakes: BTreeMap::new(),
            })
        }
    }

    /// A Tack lock file with a GitHub input `o/<name>` for each of `pins`, with these fields too.
    fn tack_lock(pins: &[(&str, JsonValue)]) -> String {
        let mut lock = JsonMap::new();
        for (name, more) in pins {
            let mut pin = serde_json::json!({
                "type": "github", "owner": "o", "repo": name, "rev": "1".repeat(40),
                "narHash": "sha256-old", "lastModified": 1,
            });
            let fields = more.as_object().unwrap().clone();
            pin.as_object_mut().unwrap().extend(fields);
            lock.insert((*name).to_owned(), pin);
        }
        JsonValue::Object(lock).to_string()
    }

    /// Pushes a commit with `.tack` on `parent` to the trunk of `f`.
    async fn push_tack(
        f: &ProjectFixture,
        (seed, parent): (u8, Option<&bytes::Bytes>),
        toml: &str,
        lock: &str,
    ) -> bytes::Bytes {
        let mut objects = Objects::new();
        let files = [
            ("pins.lock.json", lock.as_bytes()),
            ("pins.toml", toml.as_bytes()),
        ];
        let dir = objects.tree(&files);
        let root = objects.tree_entries(&[("40000", ".tack", &dir)]);
        let parents: Vec<&bytes::Bytes> = parent.into_iter().collect();
        let commit = objects.commit(seed, &parents, &root, "tack");
        f.push(objects, vec![update("main", parent, Some(&commit))])
            .await;
        commit
    }

    #[tokio::test]
    async fn pins_that_only_tack_moves_stay_and_are_named() {
        let f = ProjectFixture::new("alice/tack-held").await;
        let id = rows_id(&f).await;
        let updater = Updater {
            state: &f.state,
            actor: &f.alice.user.id,
            consumer: &id,
        };
        let toml = r#"
[signers]
alice = "ssh-ed25519 AAAA"
[groups.trusted]
signers = ["alice"]
[inputs.free]
url = "github:o/free"
[inputs.signed]
url = "github:o/signed"
signers = ["alice"]
[inputs.trusted.grouped]
url = "github:o/grouped"
[inputs.frozen]
url = "github:o/frozen"
frozen = true
[inputs.tagged]
url = "github:o/tagged"
tag = "v{version}"
[inputs.patched]
url = "github:o/patched"
patches = ["fix.patch"]
[inputs.once-patched]
url = "github:o/once-patched"
[inputs.moved]
url = "github:other/moved"
[inputs.exact]
url = "github:o/exact?rev=1111111111111111111111111111111111111111"
"#;
        let none = || serde_json::json!({});
        let lock = tack_lock(&[
            (
                "free",
                serde_json::json!({ "signedBy": { "signer": "bob" }, "archive": { "hash": "x" } }),
            ),
            ("signed", none()),
            ("grouped", none()),
            ("frozen", none()),
            ("tagged", serde_json::json!({ "tag": "v1", "version": "1" })),
            ("patched", none()),
            ("once-patched", serde_json::json!({ "patched": {} })),
            ("moved", none()),
            ("exact", none()),
            ("stale", none()),
        ]);
        let run = async |toml: &str| update_tack_lock(&updater, &lock, toml, "", &NewCommits).await;
        let done = run(toml).await.unwrap();
        let names: Vec<_> = done.updated.iter().map(|input| &*input.name).collect();
        assert_eq!(names, ["free"]);
        assert_eq!(done.failed, [String::new(); 0]);
        for held in [
            "signed (needs a signature of alice",
            "grouped (needs a signature of alice",
            "frozen (frozen)",
            "tagged (follows the tags",
            "patched (has patches)",
            "once-patched (has patches)",
            "moved (its URL changed",
            "exact (pinned rev)",
            "stale (not declared",
        ] {
            let named = done.skipped.iter().any(|skipped| skipped.starts_with(held));
            assert!(named, "{held}: {:?}", done.skipped);
        }
        let (old, new): (JsonValue, JsonValue) = (
            serde_json::from_str(&lock).unwrap(),
            serde_json::from_str(&done.text).unwrap(),
        );
        for (name, pin) in old.as_object().unwrap() {
            assert_eq!(*pin == new[name], name != "free", "{name}");
        }
        // Nothing of the old commit stays.
        assert!(new["free"].get("signedBy").is_none() && new["free"].get("archive").is_none());

        // Tack refuses this one, and the signers of the input aren't known.
        let broken = toml.replace("signers = [\"alice\"]", "signers = \"alice\"");
        let error = run(&broken).await.err().unwrap().to_string();
        assert!(error.contains("must be an array"), "{error}");
    }

    #[tokio::test]
    async fn a_failed_lookup_is_an_error_and_tried_again_soon() {
        let f = ProjectFixture::new("alice/outage").await;
        let toml = "[inputs.gone]\nurl = \"github:o/gone\"\n";
        let lock = tack_lock(&[("gone", serde_json::json!({}))]);
        push_tack(&f, (1, None), toml, &lock).await;
        let id = rows_id(&f).await;
        let now = now_millis();
        let sql = "INSERT INTO lock_update_schedules (project_id, enabled, cadence, actor_user_id, next_run_at)
             VALUES (?, 1, 'monthly', ?, ?)";
        let values = [
            id.as_str().into(),
            f.alice.id.as_str().into(),
            (now - 1).into(),
        ];
        f.state
            .db
            .execute_raw(statement(sql, values))
            .await
            .unwrap();
        let ran = run_due_schedules_with(&f.state, now, Arc::new(NewCommits)).await;
        assert_eq!(ran.unwrap(), 1);
        let schedule = read_schedule(&f.state.db, id.as_str()).await.unwrap();
        assert_eq!(schedule.last_status.as_deref(), Some("error"));
        let message = schedule.last_message.unwrap();
        assert!(
            message.contains("gone (GitHub API returned 502"),
            "{message}"
        );
        assert_eq!(schedule.next_run_at, Some(now + RETRY));

        let running = Running::start(&id).unwrap();
        let path = f.project_path();
        let target = LockUpdateTarget::Tack;
        let run = || execute_lock_update(&f.state, &f.alice.id, &path, target, "", &NewCommits);
        assert_eq!(run().await.unwrap_err().code, RUNS_ALREADY);
        drop(running);
        let done = run().await.unwrap();
        assert_eq!((done.updated.len(), done.failed.len()), (0, 1));
    }

    #[tokio::test]
    async fn an_update_neither_undoes_an_edit_nor_merges_a_held_pin() {
        let f = ProjectFixture::new("alice/tack-merge").await;
        let toml = "[inputs.lib]\nurl = \"github:o/lib\"\n";
        let lock = tack_lock(&[("lib", serde_json::json!({}))]);
        let base = push_tack(&f, (1, None), toml, &lock).await;
        let id = rows_id(&f).await;
        let path = f.project_path();
        let target = LockUpdateTarget::Tack;
        let run = || execute_lock_update(&f.state, &f.alice.id, &path, target, "", &NewCommits);
        let number = run().await.unwrap().proposal_number.unwrap();
        let proposal = f.row(number.into()).await.unwrap().proposal.id;
        let head = async || {
            let latest = proposal_rows::latest_revision(&f.state.db, &proposal).await;
            latest.unwrap().unwrap().head_commit_id
        };
        let updated = head().await;
        let finished = Finished {
            passed: true,
            evaluated: true,
        };
        let refusal = async || {
            let impact = ProposalNixImpact {
                base_commit: Some(hex::encode(&base)),
                ..harmless(&updated)
            };
            merge_refusal(&f.state, &path, &id, &finished, &impact)
                .await
                .unwrap()
        };
        assert_eq!(refusal().await, None);

        // Whoever edits another file of the proposal doesn't stop its updates.
        let edit = async |file: &str, contents: &str| {
            let edit = FileEdit {
                file: RepoPathBuf::from_internal_string(file).unwrap(),
                base: CommitId::try_from_hex(&head().await).unwrap(),
                contents: contents.into(),
                more: vec![],
                message: "mine".into(),
                key: file.into(),
                updater: false,
            };
            let to = SaveTo::Proposal {
                number,
                to: "main".into(),
            };
            file_edit::save(&f.state, &f.alice.user.id, &path, edit, to)
                .await
                .unwrap();
        };
        edit("README", "x").await;
        let again = run().await.unwrap();
        assert_eq!(again.proposal_number, Some(number));
        let mine = tack_lock(&[("lib", serde_json::json!({ "rev": "3".repeat(40) }))]);
        edit(".tack/pins.lock.json", &mine).await;
        let edited = head().await;
        let refused = run().await.unwrap_err();
        assert_eq!(refused.code, "edited_by_others");
        assert_eq!(head().await, edited);

        // Trunk asks for a signature by now.
        let signed = format!("[signers]\na = \"ssh-ed25519 A\"\n{toml}signers = [\"a\"]\n");
        push_tack(&f, (2, Some(&base)), &signed, &lock).await;
        let refused = refusal().await.unwrap();
        assert!(refused.contains("needs a signature of a"), "{refused}");
        // A tag with the name of the head doesn't stand for it.
        let trunk = f
            .target(shelter_proto::pb::RefKind::Bookmark, "main")
            .await
            .unwrap();
        let head = hex::decode(head().await).unwrap().into();
        f.decoy_tag(&head, &trunk).await;
        assert_eq!(refusal().await, Some(refused));
    }

    #[tokio::test]
    async fn an_update_proposal_from_before_the_records_is_replaced() {
        let f = ProjectFixture::new("alice/tack-upgrade").await;
        let toml = "[inputs.lib]\nurl = \"github:o/lib\"\n";
        let lock = tack_lock(&[("lib", serde_json::json!({}))]);
        let base = push_tack(&f, (1, None), toml, &lock).await;
        let id = rows_id(&f).await;
        let path = f.project_path();
        let target = LockUpdateTarget::Tack;
        let run = async |resolver: &dyn UpstreamResolver| {
            execute_lock_update(&f.state, &f.alice.id, &path, target, "", resolver)
                .await
                .unwrap()
        };
        let head = async |number: i32| {
            let proposal = f.row(number.into()).await.unwrap().proposal.id;
            let latest = proposal_rows::latest_revision(&f.state.db, &proposal).await;
            latest.unwrap().unwrap().head_commit_id
        };
        let old = run(&NewCommits).await.proposal_number.unwrap();
        let old_head = head(old).await;
        // What a database of an earlier version has.
        f.state
            .db
            .execute_unprepared(
                "DELETE FROM lock_update_commits; DELETE FROM lock_update_proposals",
            )
            .await
            .unwrap();

        // It has the newest commit already.
        let same = run(&NewCommits).await;
        assert_eq!(
            (same.proposal_number, same.reused_proposal),
            (Some(old), true)
        );
        assert!(
            same.message.contains("already contains"),
            "{}",
            same.message
        );

        // It doesn't merge by itself, and the reason is the real one.
        let impact = ProposalNixImpact {
            base_commit: Some(hex::encode(&base)),
            ..harmless(&old_head)
        };
        let finished = Finished {
            passed: true,
            evaluated: true,
        };
        let refused = merge_refusal(&f.state, &path, &id, &finished, &impact);
        let refused = refused.await.unwrap().unwrap();
        assert!(refused.contains(UNRECORDED), "{refused}");

        let lib = || ("o".to_owned(), "lib".to_owned());
        let newer = |rev: &str| StubResolver {
            commits: BTreeMap::from([(
                lib(),
                ResolvedCommit {
                    rev: rev.repeat(40),
                    last_modified: 3,
                },
            )]),
            hashes: BTreeMap::from([(("o".into(), "lib".into(), rev.repeat(40)), "x".into())]),
            flakes: BTreeMap::new(),
        };
        let done = run(&newer("3")).await;
        let new = done.proposal_number.unwrap();
        assert_ne!(new, old);
        let named = format!("Proposal #{old} {UNRECORDED}");
        assert!(done.message.contains(&named), "{}", done.message);
        // Someone may have edited the old one.
        assert_eq!(head(old).await, old_head);

        // The next update goes to the new one.
        let next = run(&newer("4")).await;
        assert_eq!(
            (next.proposal_number, next.reused_proposal),
            (Some(new), true)
        );
        assert_eq!(head(old).await, old_head);
    }

    #[tokio::test]
    async fn the_token_reads_no_private_repository() {
        use treat::axum::http::{HeaderMap, StatusCode, Uri};
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let log = seen.clone();
        let answer = move |uri: Uri, headers: HeaderMap| async move {
            let path = uri.path().to_owned();
            log.lock()
                .push((path.clone(), headers.contains_key("authorization")));
            let commit = serde_json::json!({
                "sha": "2".repeat(40), "commit": { "committer": { "date": "2026-01-01T00:00:00Z" } },
            });
            match path.as_str() {
                "/repos/o/open" => (StatusCode::OK, r#"{"private":false}"#.to_owned()),
                "/repos/o/secret" => (StatusCode::OK, r#"{"private":true}"#.to_owned()),
                "/repos/o/open/commits" | "/repos/o/secret/commits" => {
                    (StatusCode::OK, serde_json::json!([commit]).to_string())
                }
                _ => (StatusCode::NOT_FOUND, String::new()),
            }
        };
        let app = treat::axum::Router::new().fallback(answer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { treat::axum::serve(listener, app).await });
        let spool = tempfile::tempdir().unwrap();
        let resolver = HttpUpstreamResolver {
            api_base: base.clone(),
            codeload_base: base,
            github_token: Some("t".into()),
            ..HttpUpstreamResolver::default_live(spool.path())
        };
        for _ in 0..2 {
            let found = resolver.resolve_github("o", "open", None).await.unwrap();
            assert_eq!(found.rev, "2".repeat(40));
        }
        let error = async |repo: &str| {
            let error = resolver.resolve_github("o", repo, None).await.unwrap_err();
            error.to_string().replace(repo, "")
        };
        assert_eq!(error("secret").await, error("nothing").await);
        let rev = "2".repeat(40);
        assert!(resolver.fetch_github("o", "secret", &rev).await.is_err());
        server.abort();
        let seen = seen.lock().clone();
        assert!(
            !seen
                .iter()
                .any(|(path, _)| path == "/repos/o/secret/commits")
        );
        assert_eq!(
            seen.iter()
                .filter(|(path, _)| path == "/repos/o/open")
                .count(),
            1
        );
        let tarball = seen.iter().find(|(path, _)| path.contains("tar.gz"));
        assert!(!tarball.unwrap().1, "the download has the token");
    }

    #[tokio::test]
    async fn an_update_merges_without_a_person_only_if_everything_is_known() {
        let f = ProjectFixture::new("alice/auto").await;
        create_project(&f.app, "alice/dep").await;
        crate::tests::set_owner(&f.state, "alice/dep", &f.alice).await;
        let c1 = push(
            &f,
            &f.alice,
            "alice/dep",
            (1, None),
            &[("flake.nix", NIX)],
            "main",
            None,
        )
        .await;
        let origin = f.state.auth_runtime.origin.clone();
        let lock = pinning(&origin, "alice/dep", &hex::encode(&c1));
        let files = [("flake.nix", NIX), ("flake.lock", &*lock)];
        push(&f, &f.alice, "alice/auto", (1, None), &files, "main", None).await;
        let files = [("flake.nix", NIX), ("a", "")];
        push(
            &f,
            &f.alice,
            "alice/dep",
            (2, Some(&c1)),
            &files,
            "main",
            Some(&c1),
        )
        .await;
        f.configure(|row| {
            row.trunk_merge_approvals_required = sea_orm::Set(0);
            row.trunk_merge_checks_pass = sea_orm::Set(false);
        })
        .await;

        let path = f.project_path();
        let id = rows_id(&f).await;
        let resolver = HttpUpstreamResolver::default_live(&f.state.data_dir);
        let target = LockUpdateTarget::Flake;
        let run = execute_lock_update(&f.state, &f.alice.user.id, &path, target, "", &resolver);
        let number = run.await.unwrap().proposal_number.unwrap();
        f.state
            .db
            .execute_raw(statement(
                "UPDATE lock_update_schedules SET auto_merge = 1, actor_user_id = ? WHERE project_id = ?",
                [f.alice.id.as_str().into(), id.as_str().into()],
            ))
            .await
            .unwrap();
        let row = f.row(number.into()).await.unwrap();
        let proposal = row.proposal.id.clone();
        let head = async || {
            let latest = proposal_rows::latest_revision(&f.state.db, &proposal)
                .await
                .unwrap();
            latest.unwrap().head_commit_id
        };
        let commit = head().await;
        let finished = async |evaluated: bool| Finished {
            passed: true,
            evaluated,
        };
        let refusal = async |evaluated: bool, impact: ProposalNixImpact| {
            let finished = finished(evaluated).await;
            merge_refusal(&f.state, &path, &id, &finished, &impact)
                .await
                .unwrap()
        };
        assert_eq!(refusal(true, harmless(&commit)).await, None);
        assert!(
            refusal(false, harmless(&commit))
                .await
                .unwrap()
                .contains("not evaluated")
        );
        let unscanned = ProposalNixImpact {
            cve_scanned: false,
            cve_built_scanned: false,
            ..harmless(&commit)
        };
        assert!(
            refusal(true, unscanned)
                .await
                .unwrap()
                .contains("not scanned")
        );
        let broken = ProposalNixImpact {
            head_eval_errors: 1,
            ..harmless(&commit)
        };
        assert!(refusal(true, broken).await.is_some());

        // Nothing happens before the evaluation, and the text gets the result once it is there.
        let ended = async |proposal: Option<&str>| {
            on_proposal_checks_finished(&f.state, &id, proposal, &commit).await;
        };
        let body = async || f.row(number.into()).await.unwrap().proposal.body;
        job(&f, "proposal", &commit, Some(proposal.as_str()), "passed").await;
        job(&f, "eval", &commit, None, "queued").await;
        ended(Some(proposal.as_str())).await;
        assert!(!body().await.contains(IMPACT_START_MARKER));
        job(&f, "eval", &commit, None, "passed").await;
        ended(None).await;
        assert!(
            body().await.contains("**Checks:** passed"),
            "{}",
            body().await
        );
        // There is no vulnerability database here, so a person has to merge it.
        let schedule = read_schedule(&f.state.db, id.as_str()).await.unwrap();
        let message = schedule.last_message.unwrap();
        assert!(message.contains("not scanned"), "{message}");
        // The next run finds nothing new, and tries the merge once more.
        let clear = "UPDATE lock_update_schedules SET last_message = NULL";
        f.state.db.execute_raw(statement(clear, [])).await.unwrap();
        let run = execute_lock_update(&f.state, &f.alice.user.id, &path, target, "", &resolver);
        let again = run.await.unwrap();
        assert!(again.message.contains("already contains"), "{again:?}");
        let schedule = read_schedule(&f.state.db, id.as_str()).await.unwrap();
        let message = schedule.last_message.unwrap();
        assert!(message.contains("not scanned"), "{message}");
        assert_eq!(
            f.row(number.into()).await.unwrap().proposal.state,
            ProposalState::Open
        );

        // A maintainer adds a commit, which would land with the rights of alice.
        let source = row.proposal.source_ref.clone();
        let edit = FileEdit {
            file: RepoPathBuf::from_internal_string("evil").unwrap(),
            base: CommitId::try_from_hex(&commit).unwrap(),
            contents: "x".into(),
            more: vec![],
            message: "more".into(),
            key: "more".into(),
            updater: false,
        };
        let to = SaveTo::Proposal {
            number,
            to: "main".into(),
        };
        assert!(source.starts_with("pr-"));
        file_edit::save(&f.state, &f.alice.user.id, &path, edit, to)
            .await
            .unwrap();
        let foreign = head().await;
        assert_ne!(foreign, commit);
        let refused = refusal(true, harmless(&foreign)).await.unwrap();
        assert!(refused.contains("someone else"), "{refused}");
        // The commit below it alone is still the updater's.
        let schedule = read_schedule(&f.state.db, id.as_str()).await.unwrap();
        let stale = auto_merge(&f.state, &schedule, &path, &id, number, &commit).await;
        assert_eq!(stale.unwrap_err().code, "stale_state");
    }

    #[tokio::test]
    async fn the_impact_does_not_overwrite_an_edit_of_the_text() {
        let f = ProjectFixture::new("alice/text").await;
        let base = push(
            &f,
            &f.alice,
            "alice/text",
            (1, None),
            &[("a", "")],
            "main",
            None,
        )
        .await;
        let files = [("a", "1")];
        push(
            &f,
            &f.alice,
            "alice/text",
            (2, Some(&base)),
            &files,
            "feat",
            None,
        )
        .await;
        let input = crate::server::proposals::service::CreateProposal {
            title: "t".into(),
            body: "first".into(),
            source: crate::server::proposals::service::ProposalSource::Bookmark("feat".into()),
            to_bookmark: None,
            draft: false,
            closes: vec![],
            cuts: vec![],
        };
        let path = f.project_path();
        crate::server::proposals::service::create(&f.state, &f.alice.user, &path, input)
            .await
            .unwrap();
        let id = f.row(1).await.unwrap().proposal.id;
        let section = format_impact_markdown(None, true);
        let edits = async {
            for edit in 0..20 {
                let sql = "UPDATE proposals SET body = body || ? WHERE id = ?";
                let values = [format!(" {edit}").into(), id.as_str().into()];
                f.state
                    .db
                    .execute_raw(statement(sql, values))
                    .await
                    .unwrap();
            }
        };
        let (written, ()) = tokio::join!(write_impact(&f.state.db, &id, &section), edits);
        // It may give up, but never lose text.
        if written.is_ok() {
            assert!(
                f.row(1)
                    .await
                    .unwrap()
                    .proposal
                    .body
                    .contains(IMPACT_START_MARKER)
            );
        }
        let body = f.row(1).await.unwrap().proposal.body;
        for edit in 0..20 {
            assert!(body.contains(&format!(" {edit}")), "{body}");
        }
    }

    #[test]
    fn keeps_the_flakes_of_a_tarball_and_refuses_deep_folders() {
        let tar = |paths: &[&str]| {
            let mut tar = tar::Builder::new(Vec::new());
            for path in paths {
                let mut header = tar::Header::new_gnu();
                header.set_size(2);
                header.set_mode(0o644);
                header.set_cksum();
                tar.append_data(&mut header, path, &b"{}"[..]).unwrap();
            }
            tar.into_inner().unwrap()
        };
        let files = ["r/flake.nix", "r/sub/flake.lock", "r/sub/other.nix"];
        let flakes = tree(&tar(&files)).unwrap().flakes().unwrap();
        assert_eq!(
            flakes.keys().collect::<Vec<_>>(),
            ["flake.nix", "sub/flake.lock"]
        );
        let deep = format!("r/{}x", "d/".repeat(MAX_NAR_DEPTH));
        assert!(tree(&tar(&[&deep])).is_err());

        // Compressed, it comes in parts, and may neither end early nor be too large.
        let tar = tar(&files);
        let mut gz = Vec::new();
        let mut deflate = zlib_rs::Deflate::new(1, true, 16 + 15);
        gz.resize(tar.len() + 1024, 0);
        let done = deflate.compress(&tar, &mut gz, zlib_rs::DeflateFlush::Finish);
        assert_eq!(done.unwrap(), zlib_rs::Status::StreamEnd);
        gz.truncate(deflate.total_out() as usize);
        let unpack = |gz: &[u8], limit: usize| {
            Tree::from_tar(Gunzip::new(gz, limit), tempfile::tempfile().unwrap())
        };
        let hash = tree(&tar).unwrap().nar_hash().unwrap();
        let unpacked = unpack(&gz, tar.len()).unwrap();
        assert_eq!(unpacked.nar_hash().unwrap(), hash);
        assert!(unpack(&gz, 600).is_err());
        assert!(unpack(&gz[..40], tar.len()).is_err());
    }

    #[test]
    fn upserts_impact_section_idempotently() {
        let base = "Updated `nixpkgs` from `aaa` to `bbb`.";
        let sec1 = format!(
            "{IMPACT_START_MARKER}\n### Nix Impact Summary\n\n- **Checks:** failed\n{IMPACT_END_MARKER}"
        );
        let once = upsert_impact_section(base, &sec1);
        assert!(once.contains("Updated `nixpkgs`"));
        assert!(once.contains("- **Checks:** failed"));

        let sec2 = format!(
            "{IMPACT_START_MARKER}\n### Nix Impact Summary\n\n- **Checks:** passed\n{IMPACT_END_MARKER}"
        );
        let twice = upsert_impact_section(&once, &sec2);
        assert!(!twice.contains("failed"));
        assert!(twice.contains("- **Checks:** passed"));
        assert_eq!(twice.matches(IMPACT_START_MARKER).count(), 1);
    }
}
