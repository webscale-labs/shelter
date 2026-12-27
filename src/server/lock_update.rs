//! On-demand and scheduled Nix lockfile update proposals for `flake.lock` and
//! `.tack/pins.lock.json`.
//!
//! Resolves upstream commits for GitHub inputs (via the GitHub REST API + codeload tarballs) and
//! same-instance Shelter projects (directly from local jj storage), computes exact Nix NAR
//! SHA-256 hashes in pure Rust without executing any untrusted repository code, rewrites the
//! lockfile, and opens or updates a single server-signed proposal targeting trunk via
//! [`crate::server::proposals::file_edit::save`].

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read as _};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::DateTime;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _};
use serde_json::Value as JsonValue;
use sha2::{Digest as _, Sha256};
use shelter_proto::ids::is_lower_hex;
use tar::EntryType;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::enums::ProposalState;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;
use crate::server::proposals::file_edit::{self, FileEdit, SaveTo};
use crate::server::proposals::rows as proposal_rows;
use crate::server::query::statement;
use crate::server::repo::files::{self, EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::tack;
use crate::server::typeid::{ProjectId, UserId};

/// How often the background scheduler checks for due lockfile update schedules.
const SCHEDULER_POLL: Duration = Duration::from_secs(300);

/// Maximum compressed tarball download size (128 MiB).
const MAX_TARBALL_DOWNLOAD: usize = 128 << 20;

/// Maximum uncompressed tar size when computing a NAR hash (512 MiB).
const MAX_UNCOMPRESSED_TAR: usize = 512 << 20;

/// Maximum files/entries in one tarball when computing a NAR hash.
const MAX_NAR_ENTRIES: usize = 200_000;

/// Maximum lockfile size we read from trunk (2 MiB).
const MAX_LOCK_BYTES: usize = 2 << 20;

/// Maximum inputs updated in a single run.
const MAX_UPDATES_PER_RUN: usize = 64;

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
    pub skipped: Vec<String>,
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
    Ok(())
}

/// Spawns the periodic background task that runs due lockfile update schedules.
pub fn spawn_scheduler(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(SCHEDULER_POLL);
        // Let startup settle before checking due schedules on the first tick.
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(err) = run_due_schedules(&state, now_millis()).await {
                tracing::warn!("scheduled lockfile updates failed: {err}");
            }
        }
    });
}

/// Runs every enabled schedule whose `next_run_at <= now`. Returns how many projects were processed.
pub async fn run_due_schedules(state: &AppState, now: i64) -> ApiResult<usize> {
    let resolver = Arc::new(HttpUpstreamResolver::default_live());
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
                    proposal = ?result.proposal_number,
                    "scheduled lockfile update finished"
                );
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
            }
        }
    }
    Ok(processed)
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

async fn read_repo_text(snapshot: &Snapshot, commit: &CommitId, name: &str) -> Option<String> {
    let rp = RepoPathBuf::from_internal_string(name).ok()?;
    match snapshot
        .read_path(commit, &rp, Some(MAX_LOCK_BYTES))
        .await
        .ok()?
    {
        PathRead::File(file) if file.kind == EntryKind::File && !file.truncated => {
            files::text(&file.bytes).map(str::to_owned)
        }
        _ => None,
    }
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
    let (has_flake_lock, has_tack_lock) = match state.registry.snapshot(project_path).await {
        Ok(snapshot) => match snapshot.resolve("trunk()").await {
            Ok(commit) => (
                read_repo_text(&snapshot, &commit, "flake.lock")
                    .await
                    .is_some(),
                read_repo_text(&snapshot, &commit, ".tack/pins.lock.json")
                    .await
                    .is_some(),
            ),
            Err(_) => (false, false),
        },
        Err(_) => (false, false),
    };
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
    let resolver = HttpUpstreamResolver::default_live();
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
    let snapshot = state.registry.snapshot(project_path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    let tack_lock = read_repo_text(&snapshot, &trunk, ".tack/pins.lock.json").await;
    let tack_toml = read_repo_text(&snapshot, &trunk, ".tack/pins.toml").await;
    let flake_lock = read_repo_text(&snapshot, &trunk, "flake.lock").await;

    let (lock_file, updated_json, updated, skipped) = match target {
        LockUpdateTarget::Tack => {
            let Some(lock) = tack_lock else {
                return Err(ApiError::bad_request(
                    "missing_lockfile",
                    "This repository has no .tack/pins.lock.json on trunk.",
                ));
            };
            let (json, updated, skipped) = update_tack_lock(
                state,
                actor,
                &lock,
                tack_toml.as_deref(),
                filter_inputs,
                resolver,
            )
            .await
            .map_err(|e| ApiError::bad_request("lock_update_failed", e.to_string()))?;
            (".tack/pins.lock.json", json, updated, skipped)
        }
        LockUpdateTarget::Flake => {
            let Some(lock) = flake_lock else {
                return Err(ApiError::bad_request(
                    "missing_lockfile",
                    "This repository has no flake.lock on trunk.",
                ));
            };
            let (json, updated, skipped) =
                update_flake_lock(Some((state, actor)), &lock, filter_inputs, resolver)
                    .await
                    .map_err(|e| ApiError::bad_request("lock_update_failed", e.to_string()))?;
            ("flake.lock", json, updated, skipped)
        }
        LockUpdateTarget::Auto => {
            if let Some(lock) = tack_lock {
                let (json, updated, skipped) = update_tack_lock(
                    state,
                    actor,
                    &lock,
                    tack_toml.as_deref(),
                    filter_inputs,
                    resolver,
                )
                .await
                .map_err(|e| ApiError::bad_request("lock_update_failed", e.to_string()))?;
                (".tack/pins.lock.json", json, updated, skipped)
            } else if let Some(lock) = flake_lock {
                let (json, updated, skipped) =
                    update_flake_lock(Some((state, actor)), &lock, filter_inputs, resolver)
                        .await
                        .map_err(|e| ApiError::bad_request("lock_update_failed", e.to_string()))?;
                ("flake.lock", json, updated, skipped)
            } else {
                return Err(ApiError::bad_request(
                    "missing_lockfile",
                    "This repository has neither .tack/pins.lock.json nor flake.lock on trunk.",
                ));
            }
        }
    };

    let now = now_millis();
    if updated.is_empty() {
        let msg = if skipped.is_empty() {
            format!("All eligible inputs in {lock_file} are already up to date.")
        } else {
            format!(
                "No updates available in {lock_file} ({} skipped).",
                skipped.len()
            )
        };
        record_run_outcome(
            &state.db,
            project_row.id.as_str(),
            now,
            "up_to_date",
            &msg,
            None,
            None,
        )
        .await;
        return Ok(LockUpdateRunResult {
            lock_file: lock_file.to_owned(),
            updated,
            skipped,
            proposal_number: None,
            reused_proposal: false,
            message: msg,
        });
    }

    let message = format_proposal_commit_message(lock_file, &updated, &skipped);
    let edit_key = format!(
        "lock-update:{lock_file}:{}:{}",
        trunk.hex(),
        short_content_hash(&updated_json)
    );
    let file_path = RepoPathBuf::from_internal_string(lock_file)
        .map_err(|err| ApiError::internal(format!("invalid lockfile path: {err}")))?;
    let edit = FileEdit {
        file: file_path,
        base: trunk,
        contents: updated_json,
        message,
        key: edit_key,
    };

    let sched = read_schedule(&state.db, project_row.id.as_str()).await?;
    let existing = active_open_proposal(
        state,
        &project_row.id,
        &project_row.default_bookmark,
        sched.open_proposal_number,
    )
    .await;

    let (saved, reused) = match existing {
        Some((number, proposal_head)) => {
            let mut proposal_edit = edit.clone();
            if let Some(head) = proposal_head {
                proposal_edit.base = head;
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
                    record_run_outcome(
                        &state.db,
                        project_row.id.as_str(),
                        now,
                        "up_to_date",
                        &msg,
                        Some(number),
                        Some(number),
                    )
                    .await;
                    return Ok(LockUpdateRunResult {
                        lock_file: lock_file.to_owned(),
                        updated,
                        skipped,
                        proposal_number: Some(number),
                        reused_proposal: true,
                        message: msg,
                    });
                }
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
    record_run_outcome(
        &state.db,
        project_row.id.as_str(),
        now,
        "updated",
        &summary_msg,
        proposal_number,
        proposal_number,
    )
    .await;
    Ok(LockUpdateRunResult {
        lock_file: lock_file.to_owned(),
        updated,
        skipped,
        proposal_number,
        reused_proposal: reused,
        message: summary_msg,
    })
}

fn format_proposal_commit_message(
    lock_file: &str,
    updated: &[UpdatedInputSummary],
    skipped: &[String],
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
    if !skipped.is_empty() {
        body.push_str(&format!(
            "\nSkipped {} inputs ({}).\n",
            skipped.len(),
            skipped
                .iter()
                .take(8)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    body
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

    async fn fetch_github_nar_hash(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<String>;
}

struct HttpUpstreamResolver {
    client: reqwest::Client,
    api_base: String,
    codeload_base: String,
    github_token: Option<String>,
}

impl HttpUpstreamResolver {
    fn default_live() -> Self {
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
        }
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
        let url = match ref_name {
            Some(r) if !r.trim().is_empty() => {
                let encoded = percent_encoding::utf8_percent_encode(
                    r.trim(),
                    percent_encoding::NON_ALPHANUMERIC,
                );
                format!("{}/repos/{owner}/{repo}/commits/{encoded}", self.api_base)
            }
            _ => format!("{}/repos/{owner}/{repo}/commits?per_page=1", self.api_base),
        };
        let mut req = self
            .client
            .get(&url)
            .header("Accept", "application/vnd.github+json");
        if let Some(token) = &self.github_token {
            req = req.bearer_auth(token);
        }
        let resp = req
            .send()
            .await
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
            .unwrap_or_else(|| now_millis() / 1000);
        Ok(ResolvedCommit {
            rev: rev.to_owned(),
            last_modified,
        })
    }

    async fn fetch_github_nar_hash(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<String> {
        ensure!(
            valid_github_segment(owner)
                && valid_github_segment(repo)
                && rev.len() == 40
                && is_lower_hex(rev),
            "invalid GitHub tarball coordinates {owner}/{repo}@{rev}"
        );
        let url = format!("{}/{owner}/{repo}/tar.gz/{rev}", self.codeload_base);
        let mut req = self.client.get(&url);
        if let Some(token) = &self.github_token {
            req = req.bearer_auth(token);
        }
        let mut resp = req
            .send()
            .await
            .with_context(|| format!("failed downloading tarball for {owner}/{repo}@{rev}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("codeload returned {status} for {owner}/{repo}@{rev}");
        }
        let mut compressed = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            ensure!(
                compressed.len().saturating_add(chunk.len()) <= MAX_TARBALL_DOWNLOAD,
                "tarball for {owner}/{repo}@{rev} exceeds {MAX_TARBALL_DOWNLOAD} bytes"
            );
            compressed.extend_from_slice(&chunk);
        }
        tokio::task::spawn_blocking(move || nar_hash_from_tar_gz(&compressed))
            .await
            .context("NAR hashing task failed")?
    }
}

/// Updates eligible inputs in `.tack/pins.lock.json` (GitHub inputs + same-instance Shelter
/// projects), returning `(pretty_json, updated, skipped)`.
async fn update_tack_lock(
    state: &AppState,
    actor: &UserId,
    lock_text: &str,
    pins_toml_text: Option<&str>,
    filter_raw: &str,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<(String, Vec<UpdatedInputSummary>, Vec<String>)> {
    let mut root: JsonValue =
        serde_json::from_str(lock_text).context("invalid .tack/pins.lock.json")?;
    let Some(obj) = root.as_object_mut() else {
        bail!(".tack/pins.lock.json must be a JSON object");
    };
    let filter = InputFilter::parse(filter_raw);
    let config = pins_toml_text
        .and_then(|text| tack::parse_pins_toml(text).ok())
        .map(|(cfg, _)| cfg);
    let declared_map: BTreeMap<String, String> = obj
        .get("$declared")
        .and_then(JsonValue::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                .collect()
        })
        .unwrap_or_default();

    let mut group_by_input: BTreeMap<String, String> = BTreeMap::new();
    let mut url_by_input: BTreeMap<String, String> = BTreeMap::new();
    let mut omitted: BTreeSet<String> = BTreeSet::new();
    if let Some(cfg) = &config {
        for name in &cfg.omit_inputs {
            omitted.insert(name.clone());
        }
        for input in &cfg.inputs {
            if let Some(g) = &input.group {
                group_by_input.insert(input.name.clone(), g.clone());
            }
            if let Some(u) = &input.url {
                let expanded =
                    tack::expand_shorturl(u, &cfg.shorturls).unwrap_or_else(|_| u.clone());
                url_by_input.insert(input.name.clone(), expanded);
            }
        }
    }

    let keys: Vec<String> = obj
        .keys()
        .filter(|k| !k.starts_with('$'))
        .cloned()
        .collect();
    let mut updated = Vec::new();
    let mut skipped = Vec::new();

    for key in keys {
        if updated.len() >= MAX_UPDATES_PER_RUN {
            skipped.push(format!("{key} (run limit)"));
            continue;
        }
        if omitted.contains(&key) {
            continue;
        }
        let group = group_by_input.get(&key).map(String::as_str);
        if !filter.matches(&key, group) {
            continue;
        }
        let Some(pin) = obj.get(&key).and_then(JsonValue::as_object) else {
            continue;
        };
        if pin.get("submodules").and_then(JsonValue::as_bool) == Some(true)
            || pin
                .get("patches")
                .and_then(JsonValue::as_array)
                .is_some_and(|a| !a.is_empty())
        {
            skipped.push(format!("{key} (submodules/patches)"));
            continue;
        }
        let kind = pin.get("type").and_then(JsonValue::as_str).unwrap_or("");
        let current_rev = pin
            .get("rev")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let declared_url = url_by_input
            .get(&key)
            .or_else(|| declared_map.get(&key))
            .map(String::as_str);

        match kind {
            "github" => {
                let Some(owner) = pin
                    .get("owner")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                let Some(repo) = pin
                    .get("repo")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                let declared_ref = declared_url.and_then(parse_github_declared_ref);
                if matches!(declared_ref, Some(DeclaredRef::FixedSha)) {
                    skipped.push(format!("{key} (pinned rev)"));
                    continue;
                }
                let ref_name = match declared_ref {
                    Some(DeclaredRef::Branch(b)) => Some(b),
                    _ => pin
                        .get("ref")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned),
                };
                let resolved = match resolver
                    .resolve_github(&owner, &repo, ref_name.as_deref())
                    .await
                {
                    Ok(r) => r,
                    Err(err) => {
                        skipped.push(format!("{key} ({err})"));
                        continue;
                    }
                };
                if resolved.rev == current_rev {
                    continue;
                }
                let nar_hash = match resolver
                    .fetch_github_nar_hash(&owner, &repo, &resolved.rev)
                    .await
                {
                    Ok(h) => h,
                    Err(err) => {
                        skipped.push(format!("{key} ({err})"));
                        continue;
                    }
                };
                if let Some(pin_mut) = obj.get_mut(&key).and_then(JsonValue::as_object_mut) {
                    pin_mut.insert("rev".into(), JsonValue::String(resolved.rev.clone()));
                    pin_mut.insert("narHash".into(), JsonValue::String(nar_hash));
                    pin_mut.insert(
                        "lastModified".into(),
                        JsonValue::Number(resolved.last_modified.into()),
                    );
                    pin_mut.remove("signedBy");
                }
                updated.push(UpdatedInputSummary {
                    name: key,
                    old_rev: current_rev,
                    new_rev: resolved.rev,
                    source: format!("github:{owner}/{repo}"),
                });
            }
            "git" => {
                let url = pin.get("url").and_then(JsonValue::as_str).unwrap_or("");
                let Some(shelter_path) =
                    tack::shelter_project_from_url(url, &state.auth_runtime.origin)
                else {
                    skipped.push(format!("{key} (external git)"));
                    continue;
                };
                let Some(target_path) = ProjectPath::parse(&shelter_path) else {
                    continue;
                };
                if access::readable(&state.db, actor, target_path.as_str())
                    .await
                    .is_err()
                {
                    skipped.push(format!("{key} (no read access)"));
                    continue;
                }
                let Ok(target_snap) = state.registry.snapshot(&target_path).await else {
                    skipped.push(format!("{key} (project unavailable)"));
                    continue;
                };
                let ref_revset = pin
                    .get("ref")
                    .and_then(JsonValue::as_str)
                    .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
                    .filter(|r| !r.is_empty())
                    .unwrap_or("trunk()");
                let Ok(commit_id) = target_snap.resolve(ref_revset).await else {
                    skipped.push(format!("{key} (ref not found)"));
                    continue;
                };
                let new_rev = commit_id.hex();
                if new_rev == current_rev {
                    continue;
                }
                let archive = match target_snap.archive(&commit_id, "src").await {
                    Ok(a) => a,
                    Err(err) => {
                        skipped.push(format!("{key} ({err})"));
                        continue;
                    }
                };
                let last_modified = target_snap
                    .commit(&commit_id)
                    .await
                    .ok()
                    .map(|c| c.committer.timestamp.timestamp.0 / 1000)
                    .unwrap_or_else(|| now_millis() / 1000);
                let bytes = archive.bytes;
                let nar_hash =
                    match tokio::task::spawn_blocking(move || nar_hash_from_tar_gz(&bytes))
                        .await
                        .context("NAR hashing task failed")
                        .and_then(|r| r)
                    {
                        Ok(h) => h,
                        Err(err) => {
                            skipped.push(format!("{key} ({err})"));
                            continue;
                        }
                    };
                if let Some(pin_mut) = obj.get_mut(&key).and_then(JsonValue::as_object_mut) {
                    pin_mut.insert("rev".into(), JsonValue::String(new_rev.clone()));
                    pin_mut.insert("narHash".into(), JsonValue::String(nar_hash));
                    pin_mut.insert(
                        "lastModified".into(),
                        JsonValue::Number(last_modified.into()),
                    );
                    pin_mut.remove("signedBy");
                }
                updated.push(UpdatedInputSummary {
                    name: key,
                    old_rev: current_rev,
                    new_rev,
                    source: format!("shelter:{shelter_path}"),
                });
            }
            other => {
                skipped.push(format!("{key} ({other})"));
            }
        }
    }

    let mut out =
        serde_json::to_string_pretty(&root).context("failed serializing pins.lock.json")?;
    out.push('\n');
    Ok((out, updated, skipped))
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

fn cached_rev_count(project_path: &str, rev: &str) -> Option<u64> {
    static CACHE: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashMap<(String, String), u64>>,
    > = std::sync::LazyLock::new(Default::default);
    CACHE
        .lock()
        .get(&(project_path.to_owned(), rev.to_owned()))
        .copied()
}

fn store_rev_count(project_path: &str, rev: &str, count: u64) {
    static CACHE: std::sync::LazyLock<
        parking_lot::Mutex<std::collections::HashMap<(String, String), u64>>,
    > = std::sync::LazyLock::new(Default::default);
    let mut cache = CACHE.lock();
    if cache.len() >= MAX_REV_COUNT_CACHE {
        cache.clear();
    }
    cache.insert((project_path.to_owned(), rev.to_owned()), count);
}

/// Computes `narHash`, `lastModified`, and bounded/cached `revCount` for `commit_id` in
/// `target_path` off the async hot path (`spawn_blocking` for archive NAR hashing).
pub(crate) async fn compute_shelter_commit_lock_meta(
    state: &AppState,
    target_path: &ProjectPath,
    commit_id: &CommitId,
) -> anyhow::Result<ShelterCommitLockMeta> {
    let target_snap = state
        .registry
        .snapshot(target_path)
        .await
        .map_err(|e| anyhow::anyhow!("project unavailable: {e}"))?;
    let rev = commit_id.hex();
    let last_modified = target_snap
        .commit(commit_id)
        .await
        .ok()
        .map(|c| c.committer.timestamp.timestamp.0 / 1000)
        .unwrap_or_else(|| now_millis() / 1000);
    let archive = target_snap
        .archive(commit_id, "src")
        .await
        .map_err(|e| anyhow::anyhow!("failed exporting archive: {e}"))?;
    let bytes = archive.bytes;
    let nar_hash = tokio::task::spawn_blocking(move || nar_hash_from_tar_gz(&bytes))
        .await
        .context("NAR hashing task failed")??;
    let rev_count = match cached_rev_count(target_path.as_str(), &rev) {
        Some(c) => Some(c),
        None => {
            let counted = target_snap
                .rev_count(commit_id, MAX_REV_COUNT_WALK)
                .await
                .ok()
                .flatten();
            if let Some(c) = counted {
                store_rev_count(target_path.as_str(), &rev, c);
            }
            counted
        }
    };
    Ok(ShelterCommitLockMeta {
        rev,
        nar_hash,
        last_modified,
        rev_count,
    })
}

/// Resolves an input path such as `"api"` or `"api/core"` inside `flake.lock` (following `follows`
/// arrays) to its target node key.
pub(crate) fn resolve_flake_lock_input_node(
    root: &JsonValue,
    input_path: &str,
) -> anyhow::Result<String> {
    let root_key = root
        .get("root")
        .and_then(JsonValue::as_str)
        .unwrap_or("root");
    let nodes = root
        .get("nodes")
        .and_then(JsonValue::as_object)
        .context("flake.lock is missing a nodes object")?;
    let segments: Vec<&str> = input_path.split('/').filter(|s| !s.is_empty()).collect();
    ensure!(!segments.is_empty(), "empty flake.lock input path");

    fn follow_path<'a>(
        nodes: &'a serde_json::Map<String, JsonValue>,
        root_key: &'a str,
        path: &[&str],
        depth: usize,
    ) -> anyhow::Result<&'a str> {
        ensure!(depth < 64, "flake.lock follows cycle");
        let mut current = root_key;
        for seg in path {
            let inputs = nodes
                .get(current)
                .and_then(JsonValue::as_object)
                .and_then(|n| n.get("inputs"))
                .and_then(JsonValue::as_object)
                .with_context(|| format!("node {current:?} has no inputs"))?;
            match inputs.get(*seg) {
                Some(JsonValue::String(next)) => {
                    ensure!(
                        nodes.contains_key(next.as_str()),
                        "missing flake.lock node {next:?}"
                    );
                    current = next.as_str();
                }
                Some(JsonValue::Array(arr)) => {
                    let next_path: Vec<&str> = arr
                        .iter()
                        .map(|v| {
                            v.as_str()
                                .context("non-string segment in flake.lock follows")
                        })
                        .collect::<anyhow::Result<_>>()?;
                    current = follow_path(nodes, root_key, &next_path, depth + 1)?;
                }
                _ => bail!("input {seg:?} not found on flake.lock node {current:?}"),
            }
        }
        Ok(current)
    }

    Ok(follow_path(nodes, root_key, &segments, 0)?.to_owned())
}

/// Rewrites one Shelter `type = "git"` input (`input_path`, e.g. `"api"` or `"api/core"`) in
/// `flake.lock` with `meta` (and optional `new_ref` such as `"refs/heads/main"`), returning
/// pretty-printed JSON matching Nix's formatting.
pub(crate) fn rewrite_flake_lock_shelter_input(
    lock_text: &str,
    input_path: &str,
    meta: &ShelterCommitLockMeta,
    new_ref: Option<&str>,
) -> anyhow::Result<String> {
    let mut root: JsonValue = serde_json::from_str(lock_text).context("invalid flake.lock")?;
    let target_key = resolve_flake_lock_input_node(&root, input_path)?;
    let locked = root
        .get_mut("nodes")
        .and_then(JsonValue::as_object_mut)
        .and_then(|nodes| nodes.get_mut(&target_key))
        .and_then(JsonValue::as_object_mut)
        .and_then(|node| node.get_mut("locked"))
        .and_then(JsonValue::as_object_mut)
        .with_context(|| format!("flake.lock node {target_key:?} has no locked object"))?;
    ensure!(
        locked.get("type").and_then(JsonValue::as_str) == Some("git"),
        "flake.lock input {input_path:?} is not a git input"
    );
    locked.insert("rev".into(), JsonValue::String(meta.rev.clone()));
    locked.insert("narHash".into(), JsonValue::String(meta.nar_hash.clone()));
    locked.insert(
        "lastModified".into(),
        JsonValue::Number(meta.last_modified.into()),
    );
    if let Some(rev_count) = meta.rev_count {
        locked.insert("revCount".into(), JsonValue::Number(rev_count.into()));
    }
    if let Some(ref_name) = new_ref {
        locked.insert("ref".into(), JsonValue::String(ref_name.to_owned()));
    }
    let mut out = serde_json::to_string_pretty(&root).context("failed serializing flake.lock")?;
    out.push('\n');
    Ok(out)
}

/// Updates eligible GitHub and same-instance Shelter (`git+https`) inputs in `flake.lock`,
/// preserving `follows` and graph edges.
async fn update_flake_lock(
    shelter: Option<(&AppState, &UserId)>,
    lock_text: &str,
    filter_raw: &str,
    resolver: &dyn UpstreamResolver,
) -> anyhow::Result<(String, Vec<UpdatedInputSummary>, Vec<String>)> {
    let mut root: JsonValue = serde_json::from_str(lock_text).context("invalid flake.lock")?;
    let filter = InputFilter::parse(filter_raw);
    let root_key = root
        .get("root")
        .and_then(JsonValue::as_str)
        .unwrap_or("root")
        .to_owned();

    // Map node keys to their friendly root input name when directly referenced by root.
    let mut friendly_name: BTreeMap<String, String> = BTreeMap::new();
    if let Some(root_inputs) = root
        .get("nodes")
        .and_then(|n| n.get(&root_key))
        .and_then(|r| r.get("inputs"))
        .and_then(JsonValue::as_object)
    {
        for (input_name, target) in root_inputs {
            if let Some(node_key) = target.as_str() {
                friendly_name
                    .entry(node_key.to_owned())
                    .or_insert_with(|| input_name.clone());
            }
        }
    }

    let Some(nodes) = root.get_mut("nodes").and_then(JsonValue::as_object_mut) else {
        bail!("flake.lock is missing a nodes object");
    };
    let node_keys: Vec<String> = nodes.keys().filter(|k| *k != &root_key).cloned().collect();
    let mut updated = Vec::new();
    let mut skipped = Vec::new();

    for key in node_keys {
        if updated.len() >= MAX_UPDATES_PER_RUN {
            skipped.push(format!("{key} (run limit)"));
            continue;
        }
        let display_name = friendly_name
            .get(&key)
            .cloned()
            .unwrap_or_else(|| key.clone());
        if !filter.matches(&display_name, None) && !filter.matches(&key, None) {
            continue;
        }
        let Some(node) = nodes.get(&key).and_then(JsonValue::as_object) else {
            continue;
        };
        let Some(locked) = node.get("locked").and_then(JsonValue::as_object) else {
            continue;
        };
        let original = node.get("original").and_then(JsonValue::as_object);
        let kind = locked.get("type").and_then(JsonValue::as_str).unwrap_or("");
        // Respect inputs pinned to an explicit commit SHA in `original.rev`.
        if original
            .and_then(|o| o.get("rev"))
            .and_then(JsonValue::as_str)
            .is_some()
        {
            skipped.push(format!("{display_name} (pinned rev)"));
            continue;
        }

        if kind == "git" {
            let Some((state, actor)) = shelter else {
                skipped.push(format!("{display_name} (git)"));
                continue;
            };
            let url = locked.get("url").and_then(JsonValue::as_str).unwrap_or("");
            let Some(shelter_path) =
                shelter_proto::pins::match_shelter_git_url(url, &state.auth_runtime.origin)
            else {
                skipped.push(format!("{display_name} (external git)"));
                continue;
            };
            let Some(target_path) = ProjectPath::parse(&shelter_path) else {
                continue;
            };
            if access::readable(&state.db, actor, target_path.as_str())
                .await
                .is_err()
            {
                skipped.push(format!("{display_name} (no read access)"));
                continue;
            }
            let Ok(target_snap) = state.registry.snapshot(&target_path).await else {
                skipped.push(format!("{display_name} (project unavailable)"));
                continue;
            };
            let ref_revset = original
                .and_then(|o| o.get("ref"))
                .or_else(|| locked.get("ref"))
                .and_then(JsonValue::as_str)
                .map(|r| r.strip_prefix("refs/heads/").unwrap_or(r))
                .filter(|r| !r.is_empty())
                .unwrap_or("trunk()");
            let Ok(commit_id) = target_snap.resolve(ref_revset).await else {
                skipped.push(format!("{display_name} (ref not found)"));
                continue;
            };
            let current_rev = locked
                .get("rev")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned();
            if commit_id.hex() == current_rev {
                continue;
            }
            let meta = match compute_shelter_commit_lock_meta(state, &target_path, &commit_id).await
            {
                Ok(m) => m,
                Err(err) => {
                    skipped.push(format!("{display_name} ({err})"));
                    continue;
                }
            };
            if let Some(locked_mut) = nodes
                .get_mut(&key)
                .and_then(JsonValue::as_object_mut)
                .and_then(|n| n.get_mut("locked"))
                .and_then(JsonValue::as_object_mut)
            {
                locked_mut.insert("rev".into(), JsonValue::String(meta.rev.clone()));
                locked_mut.insert("narHash".into(), JsonValue::String(meta.nar_hash));
                locked_mut.insert(
                    "lastModified".into(),
                    JsonValue::Number(meta.last_modified.into()),
                );
                if let Some(rev_count) = meta.rev_count {
                    locked_mut.insert("revCount".into(), JsonValue::Number(rev_count.into()));
                }
            }
            updated.push(UpdatedInputSummary {
                name: display_name,
                old_rev: current_rev,
                new_rev: meta.rev,
                source: format!("shelter:{shelter_path}"),
            });
            continue;
        }

        if kind != "github" {
            skipped.push(format!("{display_name} ({kind})"));
            continue;
        }
        let Some(owner) = locked
            .get("owner")
            .or_else(|| original.and_then(|o| o.get("owner")))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(repo) = locked
            .get("repo")
            .or_else(|| original.and_then(|o| o.get("repo")))
            .and_then(JsonValue::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let current_rev = locked
            .get("rev")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let ref_name = original
            .and_then(|o| o.get("ref"))
            .and_then(JsonValue::as_str)
            .map(str::to_owned);

        let resolved = match resolver
            .resolve_github(&owner, &repo, ref_name.as_deref())
            .await
        {
            Ok(r) => r,
            Err(err) => {
                skipped.push(format!("{display_name} ({err})"));
                continue;
            }
        };
        if resolved.rev == current_rev {
            continue;
        }
        let nar_hash = match resolver
            .fetch_github_nar_hash(&owner, &repo, &resolved.rev)
            .await
        {
            Ok(h) => h,
            Err(err) => {
                skipped.push(format!("{display_name} ({err})"));
                continue;
            }
        };
        if let Some(locked_mut) = nodes
            .get_mut(&key)
            .and_then(JsonValue::as_object_mut)
            .and_then(|n| n.get_mut("locked"))
            .and_then(JsonValue::as_object_mut)
        {
            locked_mut.insert("rev".into(), JsonValue::String(resolved.rev.clone()));
            locked_mut.insert("narHash".into(), JsonValue::String(nar_hash));
            locked_mut.insert(
                "lastModified".into(),
                JsonValue::Number(resolved.last_modified.into()),
            );
        }
        updated.push(UpdatedInputSummary {
            name: display_name,
            old_rev: current_rev,
            new_rev: resolved.rev,
            source: format!("github:{owner}/{repo}"),
        });
    }

    let mut out = serde_json::to_string_pretty(&root).context("failed serializing flake.lock")?;
    out.push('\n');
    Ok((out, updated, skipped))
}

#[derive(Debug, PartialEq, Eq)]
enum DeclaredRef {
    FixedSha,
    Branch(String),
}

fn parse_github_declared_ref(url: &str) -> Option<DeclaredRef> {
    let rest = url.strip_prefix("github:")?;
    let (path_part, query) = rest.split_once('?').unwrap_or((rest, ""));
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "rev" && !v.is_empty() {
                return Some(DeclaredRef::FixedSha);
            }
            if k == "ref" && !v.is_empty() {
                return Some(DeclaredRef::Branch(v.to_owned()));
            }
        }
    }
    let mut parts = path_part.splitn(3, '/');
    let _owner = parts.next()?;
    let _repo = parts.next()?;
    let third = parts.next()?.trim();
    if third.is_empty() {
        return None;
    }
    if third.len() == 40 && is_lower_hex(third) {
        Some(DeclaredRef::FixedSha)
    } else {
        Some(DeclaredRef::Branch(third.to_owned()))
    }
}

// ---------------------------------------------------------------------------
// Pure-Rust canonical Nix NAR SHA-256 hasher over gzip-compressed tarballs.
// ---------------------------------------------------------------------------

enum NarNode {
    File { executable: bool, bytes: Vec<u8> },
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

/// Decompresses a `.tar.gz` archive (stripping its single top-level directory prefix, matching
/// Nix's `fetchTree` tarball unpacking) and returns its canonical SRI NAR hash (`sha256-...`).
pub fn nar_hash_from_tar_gz(compressed: &[u8]) -> anyhow::Result<String> {
    let tar_bytes = gunzip_bounded(compressed, MAX_UNCOMPRESSED_TAR)?;
    nar_hash_from_tar(&tar_bytes)
}

fn gunzip_bounded(input: &[u8], limit: usize) -> anyhow::Result<Vec<u8>> {
    let mut inflate = zlib_rs::Inflate::new(true, 16 + 15);
    let mut out = Vec::new();
    let mut in_pos = 0usize;
    let mut chunk = vec![0u8; 64 << 10];
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[in_pos..], &mut chunk, zlib_rs::InflateFlush::NoFlush)
            .map_err(|err| anyhow::anyhow!("gzip decompression failed: {err:?}"))?;
        let consumed = (inflate.total_in() - before_in) as usize;
        let produced = (inflate.total_out() - before_out) as usize;
        in_pos += consumed;
        ensure!(
            out.len().saturating_add(produced) <= limit,
            "decompressed tarball exceeds {limit} bytes"
        );
        out.extend_from_slice(&chunk[..produced]);
        match status {
            zlib_rs::Status::StreamEnd => return Ok(out),
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => {
                if consumed == 0 && produced == 0 {
                    bail!("truncated gzip stream");
                }
            }
        }
    }
}

/// Computes the canonical Nix NAR SHA-256 SRI hash of a tar archive after stripping its single
/// common top-level directory prefix.
pub fn nar_hash_from_tar(tar_bytes: &[u8]) -> anyhow::Result<String> {
    let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
    let mut root = NarNode::Directory(BTreeMap::new());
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
        match kind {
            EntryType::Directory => {
                root.insert(&parts, NarNode::Directory(BTreeMap::new()))?;
            }
            EntryType::Regular | EntryType::Continuous => {
                let executable = entry.header().mode().unwrap_or(0) & 0o111 != 0;
                let mut bytes = Vec::with_capacity(entry.size().min(16 << 20) as usize);
                entry
                    .read_to_end(&mut bytes)
                    .context("failed reading tar entry")?;
                root.insert(&parts, NarNode::File { executable, bytes })?;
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

    let mut hasher = Sha256::new();
    nar_str(&mut hasher, b"nix-archive-1");
    hash_nar_node(&mut hasher, &root);
    Ok(format!("sha256-{}", BASE64.encode(hasher.finalize())))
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
    let rem = data.len() % 8;
    if rem != 0 {
        hasher.update(&[0u8; 8][..8 - rem]);
    }
}

fn hash_nar_node(hasher: &mut Sha256, node: &NarNode) {
    nar_str(hasher, b"(");
    nar_str(hasher, b"type");
    match node {
        NarNode::File { executable, bytes } => {
            nar_str(hasher, b"regular");
            if *executable {
                nar_str(hasher, b"executable");
                nar_str(hasher, b"");
            }
            nar_str(hasher, b"contents");
            nar_str(hasher, bytes);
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
                hash_nar_node(hasher, child);
                nar_str(hasher, b")");
            }
        }
    }
    nar_str(hasher, b")");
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

/// Renders a Markdown impact summary from [`ProposalNixImpact`] for automated lockfile update
/// proposals.
pub(crate) fn format_impact_markdown(
    impact: &crate::server::ci_automation::ProposalNixImpact,
    checks_passed: bool,
) -> String {
    let mut out = String::new();
    out.push_str(IMPACT_START_MARKER);
    out.push_str("\n### Nix Impact Summary\n\n");
    out.push_str(&format!(
        "- **Checks:** {}\n",
        if checks_passed { "passed" } else { "failed" }
    ));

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
    } else if !impact.cve_diffs.is_empty() {
        out.push_str("- **CVEs:** 0 new vulnerabilities introduced\n");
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

/// Called after a proposal CI check finishes. If the proposal is this project's active automated
/// lockfile update proposal, refreshes its Markdown impact summary and (when opt-in `auto_merge`
/// is enabled, checks passed, zero eval errors, zero new CVEs, and merge gates allow) lands it
/// onto trunk automatically.
pub(crate) async fn on_proposal_checks_finished(
    state: &AppState,
    project_id: &ProjectId,
    proposal_id: &str,
    commit_id: &str,
    passed: bool,
) {
    let Ok(sched) = read_schedule(&state.db, project_id.as_str()).await else {
        return;
    };
    let Some(open_number) = sched.open_proposal_number else {
        return;
    };
    let Ok(Some(prop_row)) = proposal_rows::by_number(&state.db, project_id, open_number).await
    else {
        return;
    };
    if prop_row.proposal.id.as_str() != proposal_id
        || prop_row.proposal.state != ProposalState::Open
    {
        return;
    }
    let Ok(Some(project_row)) =
        crate::server::entities::project::Entity::find_by_id(project_id.clone())
            .one(&state.db)
            .await
    else {
        return;
    };
    let Some(project_path) = ProjectPath::parse(&project_row.path) else {
        return;
    };

    // Update the proposal body with the computed Nix Impact Summary.
    let impact = crate::server::ci_automation::proposal_nix_impact_inner(
        state,
        &prop_row.proposal.author_id,
        project_path.as_str(),
        commit_id,
    )
    .await
    .ok();

    if let Some(impact_view) = &impact {
        let section = format_impact_markdown(impact_view, passed);
        let new_body = upsert_impact_section(&prop_row.proposal.body, &section);
        if new_body != prop_row.proposal.body {
            let _ = state
                .db
                .execute_raw(statement(
                    "UPDATE proposals SET body = ?, updated_at = ? WHERE id = ?",
                    [
                        new_body.into(),
                        chrono::Utc::now().into(),
                        prop_row.proposal.id.as_str().into(),
                    ],
                ))
                .await;
            state.live.touch(project_path.as_str()).await;
        }
    }

    if !sched.auto_merge || !passed {
        return;
    }

    // Require every latest check job for this proposal commit to have passed (none queued/running/failed).
    let pending_or_failed: i64 = state
        .db
        .query_one_raw(statement(
            "SELECT COUNT(*) FROM sandbox_jobs
             WHERE proposal_id = ? AND commit_id = ? AND kind = 'proposal' AND status <> 'passed'",
            [proposal_id.into(), commit_id.into()],
        ))
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get_by_index::<i64>(0).ok())
        .unwrap_or(1);
    if pending_or_failed > 0 {
        return;
    }

    // Enforce zero unresolved evaluation errors and zero newly introduced CVEs.
    if let Some(impact_view) = &impact {
        if impact_view.head_eval_errors > 0 {
            tracing::info!(
                project = %project_path,
                proposal = open_number,
                eval_errors = impact_view.head_eval_errors,
                "skipping lock-update auto-merge due to evaluation errors"
            );
            return;
        }
        let added_cves: usize = impact_view.cve_diffs.iter().map(|d| d.added.len()).sum();
        if added_cves > 0 {
            tracing::info!(
                project = %project_path,
                proposal = open_number,
                added_cves,
                "skipping lock-update auto-merge due to newly introduced CVEs"
            );
            return;
        }
    }

    let Some(actor_id) = sched
        .actor_user_id
        .as_deref()
        .and_then(|s| s.parse::<UserId>().ok())
    else {
        return;
    };
    let Ok(actor_user) = crate::server::auth::active_user(state, &actor_id).await else {
        return;
    };
    if !projects::can_maintain(&state.db, project_id, &actor_user)
        .await
        .unwrap_or(false)
    {
        return;
    }

    let mut req = crate::server::proposals::merge::MergeRequest::default();
    req.head_commit_id = commit_id.to_owned();
    req.groups = Some(1);
    req.strategy = Some(crate::server::enums::ProposalMergeStrategy::Rebase);
    req.delete_bookmark = false;
    req.close_issues = Some(true);
    match crate::server::proposals::merge::merge(
        state,
        &actor_user,
        &project_path,
        open_number,
        req,
    )
    .await
    {
        Ok(_) => {
            tracing::info!(
                project = %project_path,
                proposal = open_number,
                "auto-merged lockfile update proposal"
            );
        }
        Err(err) => {
            tracing::info!(
                project = %project_path,
                proposal = open_number,
                error = %err,
                "lockfile update auto-merge deferred by merge gates"
            );
        }
    }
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

        async fn fetch_github_nar_hash(
            &self,
            owner: &str,
            repo: &str,
            rev: &str,
        ) -> anyhow::Result<String> {
            self.hashes
                .get(&(owner.to_owned(), repo.to_owned(), rev.to_owned()))
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing hash stub for {owner}/{repo}@{rev}"))
        }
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

        let hash = nar_hash_from_tar(&tar_bytes).unwrap();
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
        let hash2 = nar_hash_from_tar(&tar2.into_inner().unwrap()).unwrap();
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
        };

        let (out, updated, skipped) = update_flake_lock(None, lock, "", &resolver).await.unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].name, "nixpkgs");
        assert_eq!(updated[0].new_rev, new_rev);
        assert!(skipped.iter().any(|s| s.contains("pinned")));
        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["nodes"]["nixpkgs"]["locked"]["rev"], new_rev);
        assert_eq!(parsed["nodes"]["nixpkgs"]["locked"]["narHash"], new_hash);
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

    #[tokio::test]
    async fn flake_lock_updates_shelter_git_inputs_with_nar_hash_and_rev_count() {
        let f = ProjectFixture::new("alice/web").await;
        create_project(&f.app, "alice/api").await;
        crate::tests::set_owner(&f.state, "alice/api", &f.alice).await;
        let mut api_objs = Objects::new();
        let c1 =
            api_objs.commit_files(1, &[], "api v1", &[("flake.nix", "{ outputs = _: {}; }\n")]);
        let c2 = api_objs.commit_files(
            2,
            &[&c1],
            "api v2",
            &[("flake.nix", "{ outputs = _: { v = 2; }; }\n")],
        );
        {
            use prost::Message as _;
            let req = crate::tests::push_request(
                api_objs.finish(),
                vec![update("main", None, Some(&c2))],
            );
            let reply = crate::tests::send_as(
                &f.app,
                "POST",
                &format!("{}/push", crate::tests::project_uri("alice/api")),
                Some(&f.alice.bearer()),
                req.encode_to_vec(),
            )
            .await;
            assert_eq!(reply.status, treat::axum::http::StatusCode::OK);
        }

        let origin = f.state.auth_runtime.origin.trim_end_matches('/');
        let c1_hex = hex::encode(&c1);
        let c2_hex = hex::encode(&c2);
        let lock = format!(
            r#"{{
              "version": 7,
              "root": "root",
              "nodes": {{
                "root": {{"inputs": {{"api": "api"}}}},
                "api": {{
                  "inputs": {{"core": "core"}},
                  "locked": {{
                    "type": "git",
                    "url": "{origin}/alice/api.git",
                    "ref": "refs/heads/main",
                    "rev": "{c1_hex}",
                    "revCount": 1,
                    "lastModified": 1700000000,
                    "narHash": "sha256-oldoldoldoldoldoldoldoldoldoldoldoldoldoldo="
                  }},
                  "original": {{
                    "type": "git",
                    "url": "{origin}/alice/api.git"
                  }}
                }},
                "core": {{
                  "locked": {{
                    "type": "git",
                    "url": "{origin}/alice/core.git",
                    "rev": "1111111111111111111111111111111111111111",
                    "narHash": "sha256-oldoldoldoldoldoldoldoldoldoldoldoldoldoldo="
                  }}
                }}
              }}
            }}"#
        );
        let resolver = StubResolver {
            commits: Default::default(),
            hashes: Default::default(),
        };
        let (out, updated, _skipped) =
            update_flake_lock(Some((&f.state, &f.alice.user.id)), &lock, "", &resolver)
                .await
                .unwrap();
        assert_eq!(updated.len(), 1);
        assert_eq!(updated[0].name, "api");
        assert_eq!(updated[0].new_rev, c2_hex);
        assert_eq!(updated[0].source, "shelter:alice/api");
        let parsed: JsonValue = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["nodes"]["api"]["locked"]["rev"], c2_hex);
        assert_eq!(parsed["nodes"]["api"]["locked"]["revCount"], 2);
        assert!(
            parsed["nodes"]["api"]["locked"]["narHash"]
                .as_str()
                .unwrap()
                .starts_with("sha256-")
        );

        // Verify nested path rewrite ("api/core") works cleanly.
        let rewritten = rewrite_flake_lock_shelter_input(
            &out,
            "api/core",
            &ShelterCommitLockMeta {
                rev: "2222222222222222222222222222222222222222".into(),
                nar_hash: "sha256-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa=".into(),
                last_modified: 1700005555,
                rev_count: Some(7),
            },
            Some("refs/heads/main"),
        )
        .unwrap();
        let reparsed: JsonValue = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(
            reparsed["nodes"]["core"]["locked"]["rev"],
            "2222222222222222222222222222222222222222"
        );
        assert_eq!(reparsed["nodes"]["core"]["locked"]["revCount"], 7);
        assert_eq!(
            reparsed["nodes"]["core"]["locked"]["ref"],
            "refs/heads/main"
        );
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
