//! Agent-first failed-build debug sessions, failure snapshots, and job-scoped `shld_` tokens
//! (`agent-docs/nix-forge-ux-plan.md` §6).
//!
//! Security invariants:
//! - Debug VMs ALWAYS run with `Network::None` — they never inherit egress rules, private fetch
//!   credentials, or SSH CA agent sockets.
//! - Failed `effect` jobs never expose live secrets or SSH keys; debug sessions for effects are
//!   marked dry-run only.
//! - Job-scoped `shld_` tokens are stored as SHA-256 hashes and are accepted ONLY by debug
//!   endpoints for their exact `(project_id, job_id)` (and `/api/v1/mcp` scoped to that job).
//!   Every other Shelter route rejects them.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD as BASE64_URL};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{SinkExt as _, StreamExt as _};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use tokio::sync::mpsc;
use treat::axum::Json;
use treat::axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use treat::axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use treat::axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::api::{QueryPairs, param};
use crate::server::auth::SignedIn;
use crate::server::ci::{self, CheckStatus, guest};
use crate::server::ci_graph::{BuildGraph, BuildNodeStatus};
use crate::server::ci_scratch::{self, CreateScratchRunRequest};
use crate::server::entities::{project, user};
use crate::server::enums::ProjectRole;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::{can_maintain, role_of};
use crate::server::query::statement;
use crate::server::server_commit::{self, NewCommit};
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};

/// Failure snapshots are retained for 2 hours by default.
pub const DEBUG_SNAPSHOT_TTL_MS: i64 = 2 * 3600 * 1000;
/// Global disk budget for stored failure snapshots (4 GiB, LRU-evicted).
pub const DEBUG_SNAPSHOT_DISK_CAP_BYTES: i64 = 4 << 30;
/// Default `shld_` token TTL (2 hours).
pub const DEFAULT_TOKEN_TTL_SECS: i64 = 2 * 3600;
/// Maximum `shld_` token TTL (24 hours).
pub const MAX_TOKEN_TTL_SECS: i64 = 24 * 3600;
/// Maximum concurrent live debug VMs per user.
pub const MAX_DEBUG_SESSIONS_PER_USER: usize = 2;
/// Maximum concurrent live debug VMs server-wide.
pub const MAX_DEBUG_SESSIONS_GLOBAL: usize = 4;
/// Idle timeout for a live debug VM without API/TTY activity (15 minutes).
pub const DEBUG_SESSION_IDLE_MS: i64 = 15 * 60 * 1000;
/// Hard lifetime cap for a single debug session (2 hours).
pub const DEBUG_SESSION_HARD_CAP_MS: i64 = 2 * 3600 * 1000;
/// Default command exec timeout (60 seconds).
pub const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 60;
/// Maximum command exec / rebuild timeout (10 minutes).
pub const MAX_EXEC_TIMEOUT_SECS: u64 = 600;
/// Maximum file bytes read or written through the debug file API (4 MiB).
pub const MAX_DEBUG_FILE_BYTES: usize = 4 << 20;
/// Maximum log tail bytes returned in `failure-context` (16 KiB).
const MAX_FAILURE_LOG_TAIL_BYTES: usize = 16 << 10;

/// Authenticated identity for debug routes and `/api/v1/mcp`.
#[derive(Clone, Debug)]
pub struct DebugTokenIdentity {
    pub token_id: String,
    pub created_by: user::Model,
    pub project_id: ProjectId,
    pub job_id: i64,
    pub can_promote_scratch: bool,
}

/// Caller authenticated either as a normal Shelter user or via a job-scoped `shld_` token.
#[derive(Clone, Debug)]
pub enum DebugCaller {
    User(user::Model),
    DebugToken(DebugTokenIdentity),
}

impl DebugCaller {
    pub fn user(&self) -> &user::Model {
        match self {
            Self::User(u) => u,
            Self::DebugToken(t) => &t.created_by,
        }
    }

    pub fn token_id(&self) -> Option<&str> {
        match self {
            Self::User(_) => None,
            Self::DebugToken(t) => Some(&t.token_id),
        }
    }

    pub fn can_promote_scratch(&self) -> bool {
        match self {
            Self::User(_) => true,
            Self::DebugToken(t) => t.can_promote_scratch,
        }
    }
}

/// Live debug VM registry stored on [`AppState`].
#[derive(Clone, Default)]
pub struct DebugHub {
    inner: Arc<Mutex<HashMap<String, Arc<ActiveDebugSession>>>>,
}

impl DebugHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reaps idle (>15 min) or hard-expired (>2 h) debug sessions and updates their audit rows.
    pub async fn reap_expired(&self, db: &DatabaseConnection) {
        let now = now_millis();
        let expired: Vec<Arc<ActiveDebugSession>> = {
            let mut map = self.inner.lock();
            let stale_ids: Vec<String> = map
                .iter()
                .filter(|(_, s)| {
                    let idle = now.saturating_sub(s.last_activity_ms.load(Ordering::Relaxed));
                    let age = now.saturating_sub(s.created_at_ms);
                    idle >= DEBUG_SESSION_IDLE_MS || age >= DEBUG_SESSION_HARD_CAP_MS
                })
                .map(|(id, _)| id.clone())
                .collect();
            stale_ids
                .into_iter()
                .filter_map(|id| map.remove(&id))
                .collect()
        };
        for session in expired {
            tracing::info!(session_id = %session.session_id, job_id = session.job_id, "reaping idle/expired debug VM");
            session.shutdown().await;
            let _ = mark_session_ended(db, &session.session_id, "expired", now).await;
        }
    }
}

struct ActiveDebugSession {
    session_id: String,
    project_id: ProjectId,
    job_id: i64,
    commit_id: String,
    user_id: UserId,
    created_at_ms: i64,
    last_activity_ms: AtomicI64,
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    vm: tokio::sync::Mutex<Option<playpen_nix::DebugVm>>,
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    _pinned_trees: Vec<crate::server::ci_shelter_pins::ExportedShelterTree>,
    _checkout: Option<ci::Checkout>,
}

impl ActiveDebugSession {
    fn touch(&self) -> i64 {
        let now = now_millis();
        self.last_activity_ms.store(now, Ordering::Relaxed);
        now
    }

    async fn shutdown(&self) {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            if let Some(vm) = self.vm.lock().await.take() {
                vm.close().await;
            }
        }
    }
}

/// Synchronizes debug snapshot, token, and session audit tables.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_debug_snapshots (
             job_id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             system TEXT NOT NULL,
             snapshot_dir TEXT NOT NULL,
             failed_drvs_json TEXT NOT NULL DEFAULT '[]',
             build_dirs_json TEXT NOT NULL DEFAULT '[]',
             size_bytes INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_debug_snapshots_expires
         ON ci_debug_snapshots (expires_at, created_at)",
        [],
    ))
    .await?;

    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_debug_tokens (
             id TEXT PRIMARY KEY,
             token_hash TEXT NOT NULL UNIQUE,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             job_id INTEGER NOT NULL,
             created_by_user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
             label TEXT NOT NULL DEFAULT '',
             can_promote_scratch INTEGER NOT NULL DEFAULT 1,
             created_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL,
             revoked_at INTEGER,
             last_used_at INTEGER
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_debug_tokens_job
         ON ci_debug_tokens (project_id, job_id, created_at)",
        [],
    ))
    .await?;

    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_debug_sessions (
             session_id TEXT PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             job_id INTEGER NOT NULL,
             user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
             token_id TEXT,
             mode TEXT NOT NULL,
             status TEXT NOT NULL DEFAULT 'active',
             exec_count INTEGER NOT NULL DEFAULT 0,
             file_write_count INTEGER NOT NULL DEFAULT 0,
             promoted_scratch_id INTEGER,
             created_at INTEGER NOT NULL,
             last_activity_at INTEGER NOT NULL,
             ended_at INTEGER
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_debug_sessions_job
         ON ci_debug_sessions (project_id, job_id, created_at)",
        [],
    ))
    .await?;
    Ok(())
}

/// Spawns periodic cleanup for idle/expired debug VMs and expired/over-budget failure snapshots.
pub fn spawn_janitor(state: AppState) {
    tokio::spawn(async move {
        let mut tick = 0u64;
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.tick().await;
        loop {
            interval.tick().await;
            state.debug_hub.reap_expired(&state.db).await;
            tick += 1;
            if tick.is_multiple_of(15)
                && let Err(err) = purge_snapshots(&state.db, &state.data_dir, now_millis()).await
            {
                tracing::warn!(%err, "failed to purge expired debug snapshots");
            }
        }
    });
}

fn snapshots_root(data_dir: &Path) -> PathBuf {
    data_dir.join("debug-snapshots")
}

/// Captures a failure snapshot for `job_id` before the CI VM closes, storing it under
/// `<data_dir>/debug-snapshots/<job_id>/` and enforcing the global 4 GiB disk cap.
pub(crate) async fn capture_failure_snapshot(
    state: &AppState,
    job_id: i64,
    project_id: &ProjectId,
    commit_id: &str,
    system: &str,
    vm: &guest::PreparedGuest,
    build_graph_json: Option<&str>,
) {
    let dest = snapshots_root(&state.data_dir).join(job_id.to_string());
    let meta = match guest::capture_debug_snapshot(vm, &dest).await {
        Ok(Some(meta)) => meta,
        Ok(None) => return, // Unsupported arch (e.g. aarch64)
        Err(err) => {
            tracing::warn!(job_id, %err, "could not capture failed-build debug snapshot");
            let _ = std::fs::remove_dir_all(&dest);
            return;
        }
    };
    let failed_drvs = extract_failed_drvs(build_graph_json);
    let now = now_millis();
    let expires_at = now.saturating_add(DEBUG_SNAPSHOT_TTL_MS);
    let failed_drvs_json = serde_json::to_string(&failed_drvs).unwrap_or_else(|_| "[]".into());
    let build_dirs_json = serde_json::to_string(&meta.build_dirs).unwrap_or_else(|_| "[]".into());
    let size_bytes = i64::try_from(meta.size_bytes).unwrap_or(i64::MAX);
    let dir_str = dest.to_string_lossy().into_owned();

    let res = state
        .db
        .execute_raw(statement(
            "INSERT INTO ci_debug_snapshots
                 (job_id, project_id, commit_id, system, snapshot_dir, failed_drvs_json, build_dirs_json, size_bytes, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (job_id) DO UPDATE SET
                 snapshot_dir = excluded.snapshot_dir,
                 failed_drvs_json = excluded.failed_drvs_json,
                 build_dirs_json = excluded.build_dirs_json,
                 size_bytes = excluded.size_bytes,
                 created_at = excluded.created_at,
                 expires_at = excluded.expires_at",
            [
                job_id.into(),
                project_id.as_str().into(),
                commit_id.into(),
                system.into(),
                dir_str.into(),
                failed_drvs_json.into(),
                build_dirs_json.into(),
                size_bytes.into(),
                now.into(),
                expires_at.into(),
            ],
        ))
        .await;
    if let Err(err) = res {
        tracing::warn!(job_id, %err, "failed to record debug snapshot metadata");
    }
    let _ = purge_snapshots(&state.db, &state.data_dir, now).await;
}

/// Removes expired failure snapshots and LRU-evicts oldest snapshots until total disk usage is
/// within [`DEBUG_SNAPSHOT_DISK_CAP_BYTES`].
pub async fn purge_snapshots(
    db: &DatabaseConnection,
    _data_dir: &Path,
    now_ms: i64,
) -> Result<u64, DbErr> {
    #[derive(FromQueryResult)]
    struct SnapRow {
        job_id: i64,
        snapshot_dir: String,
        size_bytes: i64,
        expires_at: i64,
    }
    let rows = SnapRow::find_by_statement(statement(
        "SELECT job_id, snapshot_dir, size_bytes, expires_at
         FROM ci_debug_snapshots
         ORDER BY created_at ASC, job_id ASC",
        [],
    ))
    .all(db)
    .await?;

    let mut removed = 0u64;
    let mut kept = Vec::new();
    let mut total_bytes = 0i64;

    for row in rows {
        if row.expires_at <= now_ms {
            let _ = std::fs::remove_dir_all(&row.snapshot_dir);
            let _ = db
                .execute_raw(statement(
                    "DELETE FROM ci_debug_snapshots WHERE job_id = ?",
                    [row.job_id.into()],
                ))
                .await;
            removed += 1;
        } else {
            total_bytes = total_bytes.saturating_add(row.size_bytes.max(0));
            kept.push(row);
        }
    }

    // LRU-evict oldest snapshots while over the 4 GiB disk cap.
    for row in kept {
        if total_bytes <= DEBUG_SNAPSHOT_DISK_CAP_BYTES {
            break;
        }
        let _ = std::fs::remove_dir_all(&row.snapshot_dir);
        let _ = db
            .execute_raw(statement(
                "DELETE FROM ci_debug_snapshots WHERE job_id = ?",
                [row.job_id.into()],
            ))
            .await;
        total_bytes = total_bytes.saturating_sub(row.size_bytes.max(0));
        removed += 1;
    }

    Ok(removed)
}

fn extract_failed_drvs(build_graph_json: Option<&str>) -> Vec<String> {
    let Some(raw) = build_graph_json else {
        return Vec::new();
    };
    let Ok(graph) = BuildGraph::parse(raw) else {
        return Vec::new();
    };
    graph
        .nodes
        .into_iter()
        .filter(|n| n.status == BuildNodeStatus::Failed)
        .filter_map(|n| n.drv_path)
        .collect()
}

// =============================================================================
// Job-Scoped Debug Tokens (`shld_...`)
// =============================================================================

pub fn hash_debug_token(raw: &str) -> String {
    hex::encode(sha2::Sha256::digest(raw.as_bytes()))
}

fn generate_debug_token() -> ApiResult<(String, String)> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| {
        ApiError::internal(format!("failed to generate random debug token: {err}"))
    })?;
    let raw = format!("shld_{}", BASE64_URL.encode(bytes));
    let mut id_bytes = [0u8; 8];
    getrandom::fill(&mut id_bytes)
        .map_err(|err| ApiError::internal(format!("failed to generate token id: {err}")))?;
    let id = format!("dtok_{}", hex::encode(id_bytes));
    Ok((id, raw))
}

/// Verifies a `shld_` bearer token against `ci_debug_tokens` and updates `last_used_at`.
pub async fn verify_debug_token(state: &AppState, raw: &str) -> ApiResult<DebugTokenIdentity> {
    if !raw.starts_with("shld_") || raw.len() < 20 {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_debug_token",
            "Malformed job-scoped debug token",
        ));
    }
    let hash = hash_debug_token(raw);
    let now = now_millis();

    #[derive(FromQueryResult)]
    struct Row {
        id: String,
        project_id: ProjectId,
        job_id: i64,
        created_by_user_id: UserId,
        can_promote_scratch: i64,
        expires_at: i64,
        revoked_at: Option<i64>,
    }

    let row = Row::find_by_statement(statement(
        "SELECT id, project_id, job_id, created_by_user_id, can_promote_scratch, expires_at, revoked_at
         FROM ci_debug_tokens
         WHERE token_hash = ?",
        [hash.into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_debug_token",
            "Debug token is invalid or unknown",
        )
    })?;

    if row.revoked_at.is_some() {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "revoked_debug_token",
            "Debug token has been revoked",
        ));
    }
    if row.expires_at <= now {
        return Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "expired_debug_token",
            "Debug token has expired",
        ));
    }

    let created_by = crate::server::auth::active_user(state, &row.created_by_user_id).await?;
    let _ = state
        .db
        .execute_raw(statement(
            "UPDATE ci_debug_tokens SET last_used_at = ? WHERE id = ?",
            [now.into(), row.id.as_str().into()],
        ))
        .await;

    Ok(DebugTokenIdentity {
        token_id: row.id,
        created_by,
        project_id: row.project_id,
        job_id: row.job_id,
        can_promote_scratch: row.can_promote_scratch != 0,
    })
}

/// Summary of an active or revoked job-scoped debug token (never includes raw secret).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DebugTokenSummary {
    pub id: String,
    pub job_id: i64,
    pub label: String,
    pub can_promote_scratch: bool,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Returned once when a `shld_` debug token is minted.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedDebugToken {
    pub id: String,
    #[form(sensitive)]
    pub token: String,
    pub job_id: i64,
    pub label: String,
    pub can_promote_scratch: bool,
    pub expires_at: DateTime<Utc>,
}

/// Request body for `POST .../debug-tokens`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct MintDebugTokenRequest {
    #[serde(default)]
    pub label: String,
    pub ttl_secs: Option<i64>,
    pub can_promote_scratch: Option<bool>,
}

/// Browser-facing debug availability and active token list for a CI job.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct JobDebugInfo {
    pub job_id: i64,
    pub project_path: String,
    pub kind: String,
    pub status: String,
    pub commit_id: String,
    pub ci_enabled: bool,
    pub can_debug: bool,
    pub snapshot_available: bool,
    pub snapshot_expires_at: Option<DateTime<Utc>>,
    pub build_dirs: Vec<String>,
    pub failed_drvs: Vec<String>,
    pub effect_dry_run: bool,
    #[form(sensitive)]
    pub active_tokens: Vec<DebugTokenSummary>,
    pub server_origin: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailedDrvSummary {
    pub drv_path: Option<String>,
    pub label: String,
    pub phase: Option<String>,
    pub elapsed_ms: Option<u64>,
    pub log_tail: Vec<String>,
}

/// 1-shot orientation payload returned by `GET .../failure-context` (no VM boot required).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailureContext {
    pub job_id: i64,
    pub project_path: String,
    pub kind: String,
    pub status: String,
    pub commit_id: String,
    pub before_commit: Option<String>,
    pub proposal_number: Option<i64>,
    pub target_system: String,
    pub failed_drvs: Vec<FailedDrvSummary>,
    pub diagnostics: Vec<String>,
    pub log_tail: String,
    pub build_dirs: Vec<String>,
    pub snapshot_available: bool,
    pub snapshot_expires_at: Option<DateTime<Utc>>,
    pub effect_dry_run: bool,
    pub changes_summary: Option<serde_json::Value>,
    pub hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugSessionSummary {
    pub session_id: String,
    pub job_id: i64,
    pub project_path: String,
    pub mode: String,
    pub failed_drvs: Vec<String>,
    pub build_dirs: Vec<String>,
    pub workspace: String,
    pub effect_dry_run: bool,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ExecRequestBody {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    pub drv_env: Option<String>,
    pub stdin: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecResponseBody {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadFileResponse {
    pub path: String,
    pub encoding: String,
    pub content: String,
    pub size: usize,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WriteFileBody {
    pub content: String,
    #[serde(default)]
    pub encoding: Option<String>,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteFileResponse {
    pub path: String,
    pub bytes_written: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListDirEntry {
    pub name: String,
    pub kind: String,
    pub size: Option<u64>,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListDirResponse {
    pub path: String,
    pub entries: Vec<ListDirEntry>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RebuildBody {
    #[serde(default)]
    pub targets: Vec<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RebuildResponse {
    pub passed: bool,
    pub status: String,
    pub log: String,
    pub graph: Option<BuildGraph>,
    pub failed_drvs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub checkpoint_id: String,
    pub checkpoints: Vec<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ResetBody {
    pub checkpoint_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ResetResponse {
    pub ok: bool,
    pub reset_to: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffChange {
    pub path: String,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiffResponse {
    pub diff: String,
    pub truncated: bool,
    pub changes: Vec<DiffChange>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PromoteBody {
    pub description: Option<String>,
    #[serde(default)]
    pub run_effects: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromoteResponse {
    pub scratch_run_id: i64,
    pub job_id: Option<i64>,
    pub commit_id: String,
    pub url: String,
    pub jj_bring_back_command: String,
}

// =============================================================================
// Authorization & Job Lookup
// =============================================================================

#[derive(FromQueryResult)]
struct JobRow {
    id: i64,
    kind: String,
    commit_id: String,
    before_commit: Option<String>,
    proposal_id: Option<String>,
    proposal_number: Option<i64>,
    status: String,
    log: Option<String>,
    build_graph: Option<String>,
    changes: Option<String>,
    target_system: String,
}

#[derive(FromQueryResult)]
struct SnapshotMetaRow {
    snapshot_dir: String,
    failed_drvs_json: String,
    build_dirs_json: String,
    expires_at: i64,
}

async fn load_job(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    job_id: i64,
) -> ApiResult<JobRow> {
    JobRow::find_by_statement(statement(
        "SELECT id, kind, commit_id, before_commit, proposal_id, proposal_number,
                status, log, build_graph, changes, target_system
         FROM sandbox_jobs
         WHERE id = ? AND project_id = ?",
        [job_id.into(), project_id.as_str().into()],
    ))
    .one(db)
    .await?
    .ok_or_else(|| ApiError::not_found("job_not_found", format!("No CI job #{job_id} in project")))
}

async fn user_can_debug_job(
    db: &DatabaseConnection,
    user: &user::Model,
    project: &project::Model,
    job: &JobRow,
) -> ApiResult<bool> {
    if can_maintain(db, &project.id, user).await? {
        return Ok(true);
    }
    if matches!(
        role_of(db, &project.id, user).await?,
        Some(ProjectRole::Contributor | ProjectRole::Maintainer | ProjectRole::Admin)
    ) {
        return Ok(true);
    }
    // Scratch run owners may always debug their own scratch run.
    if job.kind == "scratch" {
        let owner = db
            .query_one_raw(statement(
                "SELECT 1 FROM shelter_scratch_runs WHERE job_id = ? AND user_id = ? LIMIT 1",
                [job.id.into(), user.id.as_str().into()],
            ))
            .await?;
        if owner.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn authorize_job(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    require_user_only: bool,
) -> ApiResult<(project::Model, JobRow)> {
    if require_user_only && matches!(caller, DebugCaller::DebugToken(_)) {
        return Err(ApiError::forbidden(
            "Job-scoped debug tokens cannot mint or manage other debug tokens",
        ));
    }
    let project = match caller {
        DebugCaller::User(u) => access::readable(&state.db, &u.id, project_path.as_str()).await?,
        DebugCaller::DebugToken(tok) => {
            let p = access::readable(&state.db, &tok.created_by.id, project_path.as_str()).await?;
            if p.id != tok.project_id || job_id != tok.job_id {
                return Err(ApiError::forbidden(
                    "Debug token is scoped to a different project or CI job",
                ));
            }
            p
        }
    };
    let job = load_job(&state.db, &project.id, job_id).await?;
    if let DebugCaller::User(u) = caller
        && !user_can_debug_job(&state.db, u, &project, &job).await?
    {
        return Err(ApiError::forbidden(
            "Collaborator access (or scratch run ownership) is required to debug this CI job",
        ));
    }
    Ok((project, job))
}

async fn load_live_snapshot(
    db: &DatabaseConnection,
    job_id: i64,
) -> ApiResult<Option<SnapshotMetaRow>> {
    let now = now_millis();
    let row = SnapshotMetaRow::find_by_statement(statement(
        "SELECT snapshot_dir, failed_drvs_json, build_dirs_json, expires_at
         FROM ci_debug_snapshots
         WHERE job_id = ? AND expires_at > ?",
        [job_id.into(), now.into()],
    ))
    .one(db)
    .await?;
    Ok(row.filter(|r| Path::new(&r.snapshot_dir).join("meta.json").is_file()))
}

// =============================================================================
// Core Operations (shared by REST, Treat RPCs, and MCP)
// =============================================================================

/// Builds the 1-shot failure context for `(project_path, job_id)` without booting a VM.
pub async fn get_failure_context(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<FailureContext> {
    let (project, job) = authorize_job(state, caller, project_path, job_id, false).await?;

    // Proposal jobs store their detailed log and build graph on `proposal_ci_runs`.
    let (mut log_text, mut graph_json) =
        (job.log.clone().unwrap_or_default(), job.build_graph.clone());
    if job.kind == "proposal"
        && let Some(proposal_id) = job.proposal_id.as_deref()
    {
        #[derive(FromQueryResult)]
        struct PropRun {
            log: String,
            build_graph: Option<String>,
        }
        if let Ok(Some(pr)) = PropRun::find_by_statement(statement(
            "SELECT log, build_graph FROM proposal_ci_runs WHERE proposal_id = ? AND commit_id = ?",
            [proposal_id.into(), job.commit_id.as_str().into()],
        ))
        .one(&state.db)
        .await
        {
            if log_text.is_empty() {
                log_text = pr.log;
            }
            if graph_json.is_none() {
                graph_json = pr.build_graph;
            }
        }
    }

    let parsed_graph = graph_json
        .as_deref()
        .and_then(|j| BuildGraph::parse(j).ok());
    let mut failed_drvs = Vec::new();
    let mut diagnostics = Vec::new();
    if let Some(graph) = parsed_graph {
        diagnostics = graph.diagnostics;
        for node in graph.nodes {
            if node.status == BuildNodeStatus::Failed {
                let tail_start = node.log_lines.len().saturating_sub(40);
                failed_drvs.push(FailedDrvSummary {
                    drv_path: node.drv_path,
                    label: node.label,
                    phase: node.phase,
                    elapsed_ms: node.elapsed_ms.and_then(|v| u64::try_from(v).ok()),
                    log_tail: node.log_lines[tail_start..].to_vec(),
                });
            }
        }
    }

    let snap = load_live_snapshot(&state.db, job.id).await?;
    let build_dirs: Vec<String> = snap
        .as_ref()
        .and_then(|s| serde_json::from_str(&s.build_dirs_json).ok())
        .unwrap_or_default();
    if failed_drvs.is_empty()
        && let Some(s) = &snap
        && let Ok(drvs) = serde_json::from_str::<Vec<String>>(&s.failed_drvs_json)
    {
        for drv in drvs {
            failed_drvs.push(FailedDrvSummary {
                label: drv.rsplit('/').next().unwrap_or(&drv).to_owned(),
                drv_path: Some(drv),
                phase: None,
                elapsed_ms: None,
                log_tail: Vec::new(),
            });
        }
    }

    let snapshot_available = snap.is_some();
    let snapshot_expires_at = snap
        .as_ref()
        .and_then(|s| DateTime::from_timestamp_millis(s.expires_at));
    let effect_dry_run = job.kind == "effect";

    let log_tail = if log_text.len() > MAX_FAILURE_LOG_TAIL_BYTES {
        let start = log_text.ceil_char_boundary(log_text.len() - MAX_FAILURE_LOG_TAIL_BYTES);
        format!("[Earlier log truncated]\n{}", &log_text[start..])
    } else {
        log_text
    };

    let changes_summary = job
        .changes
        .as_deref()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(c).ok());

    let hint = if snapshot_available {
        "Fast failure snapshot available. Call open_debug_vm / POST debug-sessions to attach in milliseconds, inspect build_dirs with drv_env, edit files under /workspace, verify with rebuild, then promote to a scratch run."
            .to_owned()
    } else {
        "No live failure snapshot (expired or non-x86_64). Calling open_debug_vm / POST debug-sessions will cold-boot an offline debug VM with /workspace ready to edit and rebuild."
            .to_owned()
    };

    Ok(FailureContext {
        job_id: job.id,
        project_path: project.path,
        kind: job.kind,
        status: job.status,
        commit_id: job.commit_id,
        before_commit: job.before_commit,
        proposal_number: job.proposal_number,
        target_system: job.target_system,
        failed_drvs,
        diagnostics,
        log_tail,
        build_dirs,
        snapshot_available,
        snapshot_expires_at,
        effect_dry_run,
        changes_summary,
        hint,
    })
}

/// Mints a job-scoped `shld_` debug token for `(project_path, job_id)`.
pub async fn mint_debug_token(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    req: MintDebugTokenRequest,
) -> ApiResult<CreatedDebugToken> {
    let (project, job) = authorize_job(state, caller, project_path, job_id, true).await?;
    let user = caller.user();
    let label = req.label.trim().chars().take(120).collect::<String>();
    let ttl_secs = req
        .ttl_secs
        .unwrap_or(DEFAULT_TOKEN_TTL_SECS)
        .clamp(60, MAX_TOKEN_TTL_SECS);
    let can_promote = req.can_promote_scratch.unwrap_or(true);

    let (id, raw_token) = generate_debug_token()?;
    let hash = hash_debug_token(&raw_token);
    let now = now_millis();
    let expires_ms = now.saturating_add(ttl_secs.saturating_mul(1000));

    state
        .db
        .execute_raw(statement(
            "INSERT INTO ci_debug_tokens
                 (id, token_hash, project_id, job_id, created_by_user_id, label, can_promote_scratch, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            [
                id.as_str().into(),
                hash.into(),
                project.id.as_str().into(),
                job.id.into(),
                user.id.as_str().into(),
                label.as_str().into(),
                i64::from(can_promote).into(),
                now.into(),
                expires_ms.into(),
            ],
        ))
        .await?;

    Ok(CreatedDebugToken {
        id,
        token: raw_token,
        job_id: job.id,
        label,
        can_promote_scratch: can_promote,
        expires_at: DateTime::from_timestamp_millis(expires_ms).unwrap_or_else(Utc::now),
    })
}

/// Lists non-revoked, unexpired debug tokens for `(project_path, job_id)`.
pub async fn list_debug_tokens(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<Vec<DebugTokenSummary>> {
    let (project, job) = authorize_job(state, caller, project_path, job_id, true).await?;
    list_active_tokens_for_job(&state.db, &project.id, job.id).await
}

async fn list_active_tokens_for_job(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    job_id: i64,
) -> ApiResult<Vec<DebugTokenSummary>> {
    #[derive(FromQueryResult)]
    struct Row {
        id: String,
        job_id: i64,
        label: String,
        can_promote_scratch: i64,
        created_at: i64,
        expires_at: i64,
        last_used_at: Option<i64>,
        revoked_at: Option<i64>,
    }
    let now = now_millis();
    let rows = Row::find_by_statement(statement(
        "SELECT id, job_id, label, can_promote_scratch, created_at, expires_at, last_used_at, revoked_at
         FROM ci_debug_tokens
         WHERE project_id = ? AND job_id = ? AND revoked_at IS NULL AND expires_at > ?
         ORDER BY created_at DESC",
        [project_id.as_str().into(), job_id.into(), now.into()],
    ))
    .all(db)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| DebugTokenSummary {
            id: r.id,
            job_id: r.job_id,
            label: r.label,
            can_promote_scratch: r.can_promote_scratch != 0,
            created_at: DateTime::from_timestamp_millis(r.created_at).unwrap_or_else(Utc::now),
            expires_at: DateTime::from_timestamp_millis(r.expires_at).unwrap_or_else(Utc::now),
            last_used_at: r.last_used_at.and_then(DateTime::from_timestamp_millis),
            revoked_at: r.revoked_at.and_then(DateTime::from_timestamp_millis),
        })
        .collect())
}

/// Revokes a debug token for `(project_path, job_id)`.
pub async fn revoke_debug_token(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    token_id: &str,
) -> ApiResult<bool> {
    let (project, job) = authorize_job(state, caller, project_path, job_id, true).await?;
    let now = now_millis();
    let res = state
        .db
        .execute_raw(statement(
            "UPDATE ci_debug_tokens SET revoked_at = ?
             WHERE id = ? AND project_id = ? AND job_id = ? AND revoked_at IS NULL",
            [
                now.into(),
                token_id.into(),
                project.id.as_str().into(),
                job.id.into(),
            ],
        ))
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Opens a live airgapped debug VM for `(project_path, job_id)`, restoring its failure snapshot
/// when available or falling back to a cold offline boot.
pub async fn open_debug_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<DebugSessionSummary> {
    let (project, job) = authorize_job(state, caller, project_path, job_id, false).await?;
    let Some(runner) = state.ci.clone() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Live debug VMs require local Playpen sandbox CI on this server",
        ));
    };

    // Reap stale sessions before checking concurrency quotas.
    state.debug_hub.reap_expired(&state.db).await;
    let user_id = caller.user().id.clone();
    {
        let map = state.debug_hub.inner.lock();
        if map.len() >= MAX_DEBUG_SESSIONS_GLOBAL {
            return Err(ApiError::conflict(
                "debug_quota_global",
                format!(
                    "Server-wide limit of {MAX_DEBUG_SESSIONS_GLOBAL} concurrent debug VMs reached"
                ),
            ));
        }
        let user_count = map.values().filter(|s| s.user_id == user_id).count();
        if user_count >= MAX_DEBUG_SESSIONS_PER_USER {
            return Err(ApiError::conflict(
                "debug_quota_user",
                format!(
                    "You already have {MAX_DEBUG_SESSIONS_PER_USER} active debug VMs; stop one first"
                ),
            ));
        }
    }

    let checkout = ci::export_source(state, &project.id, &job.commit_id)
        .await
        .map_err(|err| ApiError::internal(format!("failed to export commit source: {err:#}")))?;

    let snap = load_live_snapshot(&state.db, job.id).await?;
    let mut failed_drvs = extract_failed_drvs(job.build_graph.as_deref());
    if failed_drvs.is_empty()
        && let Some(s) = &snap
        && let Ok(drvs) = serde_json::from_str::<Vec<String>>(&s.failed_drvs_json)
    {
        failed_drvs = drvs;
    }

    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (runner, checkout, snap);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux x86_64 or aarch64",
        ));
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let (vm, pinned_trees, mode) = if let Some(ref s) = snap {
            match guest::open_debug_vm_from_snapshot(
                &runner,
                Path::new(&s.snapshot_dir),
                &checkout.source(),
            )
            .await
            {
                Ok(vm) => (vm, Vec::new(), "snapshot".to_owned()),
                Err(err) => {
                    tracing::warn!(job_id = job.id, %err, "failed to restore debug snapshot; falling back to cold boot");
                    let (vm, trees) = guest::open_debug_vm_cold(
                        state,
                        &runner,
                        &project.id,
                        &checkout.source(),
                        &checkout.cache(),
                    )
                    .await
                    .map_err(|e| ApiError::internal(format!("failed to start debug VM: {e:#}")))?;
                    (vm, trees, "cold_boot".to_owned())
                }
            }
        } else {
            let (vm, trees) = guest::open_debug_vm_cold(
                state,
                &runner,
                &project.id,
                &checkout.source(),
                &checkout.cache(),
            )
            .await
            .map_err(|e| ApiError::internal(format!("failed to start debug VM: {e:#}")))?;
            (vm, trees, "cold_boot".to_owned())
        };

        let build_dirs = vm.discover_build_dirs().await.unwrap_or_default();
        let mut sid_bytes = [0u8; 8];
        getrandom::fill(&mut sid_bytes)
            .map_err(|err| ApiError::internal(format!("random session id failed: {err}")))?;
        let session_id = format!("dbg_{}", hex::encode(sid_bytes));
        let now = now_millis();
        let expires_ms = now.saturating_add(DEBUG_SESSION_HARD_CAP_MS);
        let expires_at = DateTime::from_timestamp_millis(expires_ms).unwrap_or_else(Utc::now);
        let effect_dry_run = job.kind == "effect";

        let session = Arc::new(ActiveDebugSession {
            session_id: session_id.clone(),
            project_id: project.id.clone(),
            job_id: job.id,
            commit_id: job.commit_id.clone(),
            user_id: user_id.clone(),
            created_at_ms: now,
            last_activity_ms: AtomicI64::new(now),
            vm: tokio::sync::Mutex::new(Some(vm)),
            _pinned_trees: pinned_trees,
            _checkout: Some(checkout),
        });

        state
            .debug_hub
            .inner
            .lock()
            .insert(session_id.clone(), session);

        let _ = state
            .db
            .execute_raw(statement(
                "INSERT INTO ci_debug_sessions
                     (session_id, project_id, job_id, user_id, token_id, mode, status, created_at, last_activity_at)
                 VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?)",
                [
                    session_id.as_str().into(),
                    project.id.as_str().into(),
                    job.id.into(),
                    user_id.as_str().into(),
                    caller.token_id().into(),
                    mode.as_str().into(),
                    now.into(),
                    now.into(),
                ],
            ))
            .await;

        Ok(DebugSessionSummary {
            session_id,
            job_id: job.id,
            project_path: project.path,
            mode,
            failed_drvs,
            build_dirs,
            workspace: "/workspace".into(),
            effect_dry_run,
            expires_at,
        })
    }
}

async fn lookup_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
) -> ApiResult<Arc<ActiveDebugSession>> {
    let (project, _job) = authorize_job(state, caller, project_path, job_id, false).await?;
    let session = state
        .debug_hub
        .inner
        .lock()
        .get(sid)
        .cloned()
        .ok_or_else(|| {
            ApiError::not_found(
                "debug_session_not_found",
                format!("No active debug session {sid:?}"),
            )
        })?;
    if session.project_id != project.id || session.job_id != job_id {
        return Err(ApiError::not_found(
            "debug_session_not_found",
            format!("No active debug session {sid:?} for this job"),
        ));
    }
    session.touch();
    Ok(session)
}

/// Runs a structured command inside an active debug VM.
pub async fn exec_in_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    req: ExecRequestBody,
) -> ApiResult<ExecResponseBody> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    if req.argv.is_empty() {
        return Err(ApiError::bad_request(
            "empty_argv",
            "argv must not be empty",
        ));
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, req);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let timeout = Duration::from_secs(
            req.timeout_secs
                .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
                .clamp(1, MAX_EXEC_TIMEOUT_SECS),
        );
        let exec_req = playpen_nix::DebugExecRequest {
            argv: req.argv,
            cwd: req.cwd,
            env: req.env.into_iter().collect(),
            drv_build_dir: req.drv_env,
            stdin: req.stdin.map(String::into_bytes),
            timeout,
            max_output_bytes: 512 << 10,
        };
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let res = vm
            .exec(exec_req)
            .await
            .map_err(|err| ApiError::bad_request("exec_failed", err.to_string()))?;
        let now = session.touch();
        let _ = bump_session_counter(&state.db, sid, "exec_count", now).await;
        Ok(ExecResponseBody {
            exit_code: res.exit_code,
            signal: res.signal,
            stdout: res.stdout,
            stderr: res.stderr,
            duration_ms: res.duration_ms,
            truncated: res.truncated,
        })
    }
}

/// Runs a command inside an active debug VM and streams stdout/stderr chunks as Server-Sent Events.
pub async fn exec_in_session_sse(
    state: AppState,
    caller: DebugCaller,
    project_path: ProjectPath,
    job_id: i64,
    sid: String,
    req: ExecRequestBody,
) -> ApiResult<Response> {
    let session = lookup_session(&state, &caller, &project_path, job_id, &sid).await?;
    if req.argv.is_empty() {
        return Err(ApiError::bad_request(
            "empty_argv",
            "argv must not be empty",
        ));
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, req);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let (tx, rx) = mpsc::channel::<Result<SseEvent, std::convert::Infallible>>(64);
        let db = state.db.clone();
        let sid_clone = sid.clone();
        tokio::spawn(async move {
            let timeout = Duration::from_secs(
                req.timeout_secs
                    .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
                    .clamp(1, MAX_EXEC_TIMEOUT_SECS),
            );
            let exec_req = playpen_nix::DebugExecRequest {
                argv: req.argv,
                cwd: req.cwd,
                env: req.env.into_iter().collect(),
                drv_build_dir: req.drv_env,
                stdin: req.stdin.map(String::into_bytes),
                timeout,
                max_output_bytes: 512 << 10,
            };
            let guard = session.vm.lock().await;
            let Some(vm) = guard.as_ref() else {
                let _ = tx
                    .send(Ok(SseEvent::default()
                        .event("error")
                        .data(r#"{"message":"Debug session has been closed"}"#)))
                    .await;
                return;
            };
            let result = vm
                .exec_streaming(exec_req, |chunk| {
                    let (ev, text) = match chunk {
                        playpen_nix::DebugStreamChunk::Stdout(s) => ("stdout", s),
                        playpen_nix::DebugStreamChunk::Stderr(s) => ("stderr", s),
                    };
                    let payload = serde_json::json!({ "data": text }).to_string();
                    let _ = tx.try_send(Ok(SseEvent::default().event(ev).data(payload)));
                })
                .await;
            let now = session.touch();
            let _ = bump_session_counter(&db, &sid_clone, "exec_count", now).await;
            match result {
                Ok(done) => {
                    let payload = serde_json::to_string(&ExecResponseBody {
                        exit_code: done.exit_code,
                        signal: done.signal,
                        stdout: done.stdout,
                        stderr: done.stderr,
                        duration_ms: done.duration_ms,
                        truncated: done.truncated,
                    })
                    .unwrap_or_default();
                    let _ = tx
                        .send(Ok(SseEvent::default().event("exit").data(payload)))
                        .await;
                }
                Err(err) => {
                    let payload = serde_json::json!({ "message": err.to_string() }).to_string();
                    let _ = tx
                        .send(Ok(SseEvent::default().event("error").data(payload)))
                        .await;
                }
            }
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
        Ok(Sse::new(stream)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response())
    }
}

/// Reads a file from an allowed root inside the debug VM.
pub async fn read_session_file(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    path: &str,
) -> ApiResult<ReadFileResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, path);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let bytes = vm
            .read_file(path, MAX_DEBUG_FILE_BYTES)
            .await
            .map_err(|err| ApiError::bad_request("read_file_failed", err.to_string()))?;
        session.touch();
        let size = bytes.len();
        let (encoding, content) = match String::from_utf8(bytes) {
            Ok(text) => ("utf8".to_owned(), text),
            Err(err) => ("base64".to_owned(), BASE64_STD.encode(err.into_bytes())),
        };
        Ok(ReadFileResponse {
            path: path.to_owned(),
            encoding,
            content,
            size,
        })
    }
}

/// Writes a file strictly inside `/workspace` in the debug VM.
pub async fn write_session_file(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    path: &str,
    body: WriteFileBody,
) -> ApiResult<WriteFileResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    let bytes = match body.encoding.as_deref().unwrap_or("utf8") {
        "utf8" | "text" => body.content.into_bytes(),
        "base64" => BASE64_STD.decode(body.content.trim()).map_err(|err| {
            ApiError::bad_request("bad_base64", format!("Invalid base64 content: {err}"))
        })?,
        other => {
            return Err(ApiError::bad_request(
                "bad_encoding",
                format!("Unsupported encoding {other:?} (expected utf8 or base64)"),
            ));
        }
    };
    if bytes.len() > MAX_DEBUG_FILE_BYTES {
        return Err(ApiError::bad_request(
            "file_too_large",
            format!("File exceeds {MAX_DEBUG_FILE_BYTES} bytes"),
        ));
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, path, bytes);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        vm.write_file(path, &bytes, body.mode)
            .await
            .map_err(|err| ApiError::bad_request("write_file_failed", err.to_string()))?;
        let now = session.touch();
        let _ = bump_session_counter(&state.db, sid, "file_write_count", now).await;
        Ok(WriteFileResponse {
            path: path.to_owned(),
            bytes_written: bytes.len(),
        })
    }
}

/// Removes a file strictly inside `/workspace` in the debug VM.
pub async fn delete_session_file(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    path: &str,
) -> ApiResult<()> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, path);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        vm.remove_file(path)
            .await
            .map_err(|err| ApiError::bad_request("delete_file_failed", err.to_string()))?;
        let now = session.touch();
        let _ = bump_session_counter(&state.db, sid, "file_write_count", now).await;
        Ok(())
    }
}

/// Lists entries in an allowed directory inside the debug VM.
pub async fn list_session_dir(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    path: &str,
) -> ApiResult<ListDirResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, path);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let entries = vm
            .list_dir(path)
            .await
            .map_err(|err| ApiError::bad_request("list_dir_failed", err.to_string()))?;
        session.touch();
        Ok(ListDirResponse {
            path: path.to_owned(),
            entries: entries
                .into_iter()
                .map(|e| ListDirEntry {
                    name: e.name,
                    kind: e.kind,
                    size: e.size,
                    mode: e.mode,
                })
                .collect(),
        })
    }
}

/// Runs an offline Nix build or flake check against `/workspace` inside the debug VM.
pub async fn rebuild_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    body: RebuildBody,
) -> ApiResult<RebuildResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, body);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let timeout = Duration::from_secs(
            body.timeout_secs
                .unwrap_or(300)
                .clamp(5, MAX_EXEC_TIMEOUT_SECS),
        );
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let outcome = vm
            .rebuild(&body.targets, timeout)
            .await
            .map_err(|err| ApiError::bad_request("rebuild_failed", err.to_string()))?;
        let now = session.touch();
        let _ = bump_session_counter(&state.db, sid, "exec_count", now).await;
        let status: CheckStatus = outcome.status.into();
        let graph = outcome.graph.as_ref().map(BuildGraph::from);
        let failed_drvs = graph
            .as_ref()
            .map(|g| {
                g.nodes
                    .iter()
                    .filter(|n| n.status == BuildNodeStatus::Failed)
                    .filter_map(|n| n.drv_path.clone())
                    .collect()
            })
            .unwrap_or_default();
        Ok(RebuildResponse {
            passed: status == CheckStatus::Passed,
            status: match status {
                CheckStatus::Passed => "passed",
                CheckStatus::Failed => "failed",
                CheckStatus::TimedOut => "timed_out",
                CheckStatus::Error => "error",
                CheckStatus::Queued => "queued",
                CheckStatus::Running => "running",
            }
            .to_owned(),
            log: outcome.log,
            graph,
            failed_drvs,
        })
    }
}

/// Saves a fast rewind checkpoint inside the debug session.
pub async fn checkpoint_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
) -> ApiResult<CheckpointResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = session;
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let mut guard = session.vm.lock().await;
        let vm = guard
            .as_mut()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let checkpoint_id = vm
            .checkpoint()
            .await
            .map_err(|err| ApiError::bad_request("checkpoint_failed", err.to_string()))?;
        let checkpoints = vm.checkpoint_ids();
        session.touch();
        Ok(CheckpointResponse {
            checkpoint_id,
            checkpoints,
        })
    }
}

/// Rewinds the debug VM + `/workspace` to the initial failure state or a saved checkpoint.
pub async fn reset_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    body: ResetBody,
) -> ApiResult<ResetResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, body);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let mut guard = session.vm.lock().await;
        let vm = guard
            .as_mut()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let target_label = body
            .checkpoint_id
            .clone()
            .unwrap_or_else(|| "initial".into());
        vm.reset(body.checkpoint_id.as_deref())
            .await
            .map_err(|err| ApiError::bad_request("reset_failed", err.to_string()))?;
        session.touch();
        Ok(ResetResponse {
            ok: true,
            reset_to: target_label,
        })
    }
}

/// Computes the unified diff between `/source` and `/workspace`.
pub async fn diff_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
) -> ApiResult<DiffResponse> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = session;
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let guard = session.vm.lock().await;
        let vm = guard
            .as_ref()
            .ok_or_else(|| ApiError::conflict("session_closed", "Debug session has been closed"))?;
        let diff = vm
            .diff_workspace()
            .await
            .map_err(|err| ApiError::internal(format!("failed to diff workspace: {err}")))?;
        session.touch();
        Ok(DiffResponse {
            diff: diff.diff,
            truncated: diff.truncated,
            changes: diff
                .changes
                .into_iter()
                .map(|c| DiffChange {
                    path: c.path,
                    kind: c.kind,
                })
                .collect(),
        })
    }
}

/// Commits `/workspace` changes via `server_commit` as a new Shelter Scratch Run.
pub async fn promote_session_to_scratch(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    body: PromoteBody,
) -> ApiResult<PromoteResponse> {
    if !caller.can_promote_scratch() {
        return Err(ApiError::forbidden(
            "This debug token is read-only and cannot promote workspace changes to a scratch run",
        ));
    }
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, body);
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Playpen debug VMs require Linux",
        ));
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let (files_to_write, removals) = {
            let guard = session.vm.lock().await;
            let vm = guard.as_ref().ok_or_else(|| {
                ApiError::conflict("session_closed", "Debug session has been closed")
            })?;
            let diff = vm
                .diff_workspace()
                .await
                .map_err(|err| ApiError::internal(format!("failed to diff workspace: {err}")))?;
            if diff.changes.is_empty() {
                return Err(ApiError::bad_request(
                    "no_changes",
                    "No files were modified in /workspace",
                ));
            }
            let mut upserts = Vec::new();
            let mut removes = Vec::new();
            for change in diff.changes {
                let repo_path = RepoPathBuf::from_relative_path(&change.path).map_err(|err| {
                    ApiError::bad_request(
                        "bad_file_path",
                        format!("Invalid changed path {:?}: {err}", change.path),
                    )
                })?;
                if change.kind == "removed" {
                    removes.push(repo_path);
                } else {
                    let guest_path = format!("/workspace/{}", change.path);
                    let data = vm
                        .read_file(&guest_path, MAX_DEBUG_FILE_BYTES)
                        .await
                        .map_err(|err| {
                            ApiError::internal(format!(
                                "failed to read changed file {:?}: {err}",
                                change.path
                            ))
                        })?;
                    upserts.push((repo_path, Bytes::from(data)));
                }
            }
            (upserts, removes)
        };

        let parent_id = CommitId::try_from_hex(&session.commit_id)
            .ok_or_else(|| ApiError::bad_request("bad_commit", "Job commit ID is malformed"))?;
        let snapshot = state.registry.snapshot(project_path).await?;
        let description = body
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("debug fix for CI job #{}", session.job_id));

        let written = server_commit::write_with_removals(
            state,
            &snapshot,
            caller.user(),
            NewCommit {
                parent: parent_id,
                files: files_to_write,
                description,
                change_id: None,
            },
            removals,
        )
        .await?;

        let new_commit_hex = hex::encode(written.id.as_bytes());
        let mut change_bytes = [0u8; 16];
        let _ = getrandom::fill(&mut change_bytes);
        let change_hex = hex::encode(change_bytes);

        let scratch = ci_scratch::create_scratch_run(
            state,
            caller.user(),
            project_path,
            CreateScratchRunRequest {
                commit_id: new_commit_hex.clone(),
                change_id: change_hex,
                run_effects: body.run_effects,
                pack_bytes: 0,
            },
        )
        .await?;

        let now = session.touch();
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE ci_debug_sessions SET promoted_scratch_id = ?, last_activity_at = ? WHERE session_id = ?",
                [scratch.id.into(), now.into(), sid.into()],
            ))
            .await;

        Ok(PromoteResponse {
            scratch_run_id: scratch.id,
            job_id: scratch.job_id,
            commit_id: new_commit_hex,
            url: scratch.url,
            jj_bring_back_command: scratch.jj_bring_back_command,
        })
    }
}

/// Immediately terminates a live debug session and frees its concurrency slot.
pub async fn close_debug_session(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
) -> ApiResult<()> {
    let (project, _job) = authorize_job(state, caller, project_path, job_id, false).await?;
    let removed = {
        let mut map = state.debug_hub.inner.lock();
        if map
            .get(sid)
            .is_some_and(|s| s.project_id == project.id && s.job_id == job_id)
        {
            map.remove(sid)
        } else {
            None
        }
    };
    let Some(session) = removed else {
        return Err(ApiError::not_found(
            "debug_session_not_found",
            format!("No active debug session {sid:?}"),
        ));
    };
    session.shutdown().await;
    let _ = mark_session_ended(&state.db, sid, "closed", now_millis()).await;
    Ok(())
}

/// Handles `WS .../debug-sessions/{sid}/tty` interactive PTY attachment.
pub async fn attach_tty_ws(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    query: &QueryPairs,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let session = lookup_session(state, caller, project_path, job_id, sid).await?;
    let cols = param(query, "cols")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(100)
        .clamp(20, 400);
    let rows = param(query, "rows")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(30)
        .clamp(5, 200);
    let drv_env = param(query, "drv_env")
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    Ok(ws.on_upgrade(move |socket| serve_tty_socket(socket, session, cols, rows, drv_env)))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientTtyFrame {
    Stdin { data: String },
    Resize { cols: u16, rows: u16 },
    Signal { signal: i32 },
}

async fn serve_tty_socket(
    mut socket: WebSocket,
    session: Arc<ActiveDebugSession>,
    cols: u16,
    rows: u16,
    drv_env: Option<String>,
) {
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = (session, cols, rows, drv_env);
        let _ = socket
            .send(WsMessage::Text(
                r#"{"type":"error","message":"Playpen debug VMs require Linux"}"#.into(),
            ))
            .await;
        return;
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        let process = {
            let guard = session.vm.lock().await;
            let Some(vm) = guard.as_ref() else {
                let _ = socket
                    .send(WsMessage::Text(
                        r#"{"type":"error","message":"Debug session has been closed"}"#.into(),
                    ))
                    .await;
                return;
            };
            match vm.spawn_pty(cols, rows, drv_env.as_deref()).await {
                Ok(proc) => proc,
                Err(err) => {
                    let payload =
                        serde_json::json!({ "type": "error", "message": err.to_string() })
                            .to_string();
                    let _ = socket.send(WsMessage::Text(payload.into())).await;
                    return;
                }
            }
        };

        let stdin = process.stdin();
        let (mut ws_tx, mut ws_rx) = socket.split();
        let mut process = process;
        let session_for_in = session.clone();

        loop {
            tokio::select! {
                out = process.next() => {
                    session.touch();
                    match out {
                        Ok(Some(playpen::Output::Stdout(bytes))) | Ok(Some(playpen::Output::Stderr(bytes))) => {
                            let text = String::from_utf8_lossy(&bytes).into_owned();
                            let frame = serde_json::json!({ "type": "stdout", "data": text }).to_string();
                            if ws_tx.send(WsMessage::Text(frame.into())).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => {
                            let status = process.status();
                            let frame = serde_json::json!({
                                "type": "exit",
                                "code": status.and_then(|s| s.code),
                                "signal": status.and_then(|s| s.signal),
                            }).to_string();
                            let _ = ws_tx.send(WsMessage::Text(frame.into())).await;
                            break;
                        }
                        Err(err) => {
                            let frame = serde_json::json!({ "type": "error", "message": err.to_string() }).to_string();
                            let _ = ws_tx.send(WsMessage::Text(frame.into())).await;
                            break;
                        }
                    }
                }
                msg = ws_rx.next() => {
                    session_for_in.touch();
                    match msg {
                        Some(Ok(WsMessage::Text(txt))) => {
                            if let Ok(frame) = serde_json::from_str::<ClientTtyFrame>(&txt) {
                                match frame {
                                    ClientTtyFrame::Stdin { data } => {
                                        let _ = stdin.write(data.as_bytes()).await;
                                    }
                                    ClientTtyFrame::Resize { cols, rows } => {
                                        let _ = process.resize(rows.clamp(5, 200), cols.clamp(20, 400)).await;
                                    }
                                    ClientTtyFrame::Signal { signal } => {
                                        let _ = process.signal(signal).await;
                                    }
                                }
                            } else {
                                let _ = stdin.write(txt.as_bytes()).await;
                            }
                        }
                        Some(Ok(WsMessage::Binary(bin))) => {
                            let _ = stdin.write(&bin).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
            }
        }
    }
}

async fn bump_session_counter(
    db: &DatabaseConnection,
    session_id: &str,
    column: &str,
    now: i64,
) -> Result<(), DbErr> {
    let sql = format!(
        "UPDATE ci_debug_sessions SET {column} = {column} + 1, last_activity_at = ? WHERE session_id = ?"
    );
    db.execute_raw(statement(&sql, [now.into(), session_id.into()]))
        .await?;
    Ok(())
}

async fn mark_session_ended(
    db: &DatabaseConnection,
    session_id: &str,
    status: &str,
    now: i64,
) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "UPDATE ci_debug_sessions SET status = ?, ended_at = ?, last_activity_at = ? WHERE session_id = ?",
        [status.into(), now.into(), now.into(), session_id.into()],
    ))
    .await?;
    Ok(())
}

// =============================================================================
// REST Dispatch Helper (boxed from rest.rs to keep stack frames small)
// =============================================================================

pub(crate) async fn handle_rest(
    state: &AppState,
    caller: &DebugCaller,
    path: &ProjectPath,
    method: &treat::axum::http::Method,
    job_id_str: &str,
    tail: &[&str],
    query: &QueryPairs,
    headers: &HeaderMap,
    ws: Option<WebSocketUpgrade>,
    body: &[u8],
) -> ApiResult<Response> {
    let job_id: i64 = job_id_str
        .parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            ApiError::bad_request("bad_job_id", format!("Invalid CI job ID {job_id_str:?}"))
        })?;

    use treat::axum::http::Method;
    match (method, tail) {
        (&Method::GET, ["failure-context"]) => {
            let ctx = get_failure_context(state, caller, path, job_id).await?;
            Ok(Json(ctx).into_response())
        }
        (&Method::GET, ["debug-tokens"]) => {
            let tokens = list_debug_tokens(state, caller, path, job_id).await?;
            Ok(Json(tokens).into_response())
        }
        (&Method::POST, ["debug-tokens"]) => {
            let req: MintDebugTokenRequest = crate::server::rest::from_json(body)?;
            let created = mint_debug_token(state, caller, path, job_id, req).await?;
            Ok((StatusCode::CREATED, Json(created)).into_response())
        }
        (&Method::DELETE, ["debug-tokens", token_id]) => {
            if !revoke_debug_token(state, caller, path, job_id, token_id).await? {
                return Err(ApiError::not_found(
                    "debug_token_not_found",
                    format!("No active debug token {token_id:?}"),
                ));
            }
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["debug-sessions"]) => {
            let session = open_debug_session(state, caller, path, job_id).await?;
            Ok((StatusCode::CREATED, Json(session)).into_response())
        }
        (&Method::DELETE, ["debug-sessions", sid]) => {
            close_debug_session(state, caller, path, job_id, sid).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::POST, ["debug-sessions", sid, "exec"]) => {
            let req: ExecRequestBody = crate::server::rest::from_json(body)?;
            let wants_sse = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.contains("text/event-stream"));
            if wants_sse {
                exec_in_session_sse(
                    state.clone(),
                    caller.clone(),
                    path.clone(),
                    job_id,
                    (*sid).to_owned(),
                    req,
                )
                .await
            } else {
                let res = exec_in_session(state, caller, path, job_id, sid, req).await?;
                Ok(Json(res).into_response())
            }
        }
        (&Method::GET, ["debug-sessions", sid, "files"]) => {
            let file_path = param(query, "path").ok_or_else(|| {
                ApiError::bad_request("missing_path", "Query parameter `path` is required")
            })?;
            let res = read_session_file(state, caller, path, job_id, sid, file_path).await?;
            Ok(Json(res).into_response())
        }
        (&Method::PUT, ["debug-sessions", sid, "files"]) => {
            let file_path = param(query, "path").ok_or_else(|| {
                ApiError::bad_request("missing_path", "Query parameter `path` is required")
            })?;
            let req: WriteFileBody = crate::server::rest::from_json(body)?;
            let res = write_session_file(state, caller, path, job_id, sid, file_path, req).await?;
            Ok(Json(res).into_response())
        }
        (&Method::DELETE, ["debug-sessions", sid, "files"]) => {
            let file_path = param(query, "path").ok_or_else(|| {
                ApiError::bad_request("missing_path", "Query parameter `path` is required")
            })?;
            delete_session_file(state, caller, path, job_id, sid, file_path).await?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        (&Method::GET, ["debug-sessions", sid, "list"]) => {
            let dir_path = param(query, "path").unwrap_or("/workspace");
            let res = list_session_dir(state, caller, path, job_id, sid, dir_path).await?;
            Ok(Json(res).into_response())
        }
        (&Method::POST, ["debug-sessions", sid, "rebuild"]) => {
            let req: RebuildBody = crate::server::rest::from_json(body)?;
            let res = rebuild_session(state, caller, path, job_id, sid, req).await?;
            Ok(Json(res).into_response())
        }
        (&Method::POST, ["debug-sessions", sid, "checkpoint"]) => {
            let res = checkpoint_session(state, caller, path, job_id, sid).await?;
            Ok(Json(res).into_response())
        }
        (&Method::POST, ["debug-sessions", sid, "reset"]) => {
            let req: ResetBody = crate::server::rest::from_json(body)?;
            let res = reset_session(state, caller, path, job_id, sid, req).await?;
            Ok(Json(res).into_response())
        }
        (&Method::GET, ["debug-sessions", sid, "diff"]) => {
            let res = diff_session(state, caller, path, job_id, sid).await?;
            Ok(Json(res).into_response())
        }
        (&Method::POST, ["debug-sessions", sid, "promote"]) => {
            let req: PromoteBody = crate::server::rest::from_json(body)?;
            let res = promote_session_to_scratch(state, caller, path, job_id, sid, req).await?;
            Ok((StatusCode::CREATED, Json(res)).into_response())
        }
        (&Method::GET, ["debug-sessions", sid, "tty"]) => {
            let Some(ws) = ws else {
                let mut resp = (
                    StatusCode::UPGRADE_REQUIRED,
                    Json(serde_json::json!({
                        "code": "upgrade_required",
                        "message": "WebSocket upgrade required for TTY endpoint"
                    })),
                )
                    .into_response();
                resp.headers_mut()
                    .insert(header::UPGRADE, HeaderValue::from_static("websocket"));
                return Ok(resp);
            };
            attach_tty_ws(state, caller, path, job_id, sid, query, ws).await
        }
        _ => Err(ApiError::not_found(
            "not_found",
            format!("Unknown CI debug endpoint {method} {}", tail.join("/")),
        )),
    }
}

// =============================================================================
// Treat Browser RPCs
// =============================================================================

/// Returns debug snapshot availability, failed derivations, and active `shld_` tokens for a job.
#[treat::rpc(browser)]
pub async fn job_debug_info(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<JobDebugInfo> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let job = load_job(&state.db, &project.id, job_id).await?;
    let can_debug = user_can_debug_job(&state.db, viewer.user(), &project, &job).await?;
    let snap = load_live_snapshot(&state.db, job.id).await?;
    let build_dirs: Vec<String> = snap
        .as_ref()
        .and_then(|s| serde_json::from_str(&s.build_dirs_json).ok())
        .unwrap_or_default();
    let mut failed_drvs = extract_failed_drvs(job.build_graph.as_deref());
    if failed_drvs.is_empty()
        && let Some(s) = &snap
        && let Ok(drvs) = serde_json::from_str::<Vec<String>>(&s.failed_drvs_json)
    {
        failed_drvs = drvs;
    }
    let active_tokens = if can_debug {
        list_active_tokens_for_job(&state.db, &project.id, job.id).await?
    } else {
        Vec::new()
    };
    Ok(JobDebugInfo {
        job_id: job.id,
        project_path: project.path,
        kind: job.kind.clone(),
        status: job.status,
        commit_id: job.commit_id,
        ci_enabled: state.ci.is_some(),
        can_debug,
        snapshot_available: snap.is_some(),
        snapshot_expires_at: snap
            .as_ref()
            .and_then(|s| DateTime::from_timestamp_millis(s.expires_at)),
        build_dirs,
        failed_drvs,
        effect_dry_run: job.kind == "effect",
        active_tokens,
        server_origin: state.auth_runtime.origin.trim_end_matches('/').to_owned(),
    })
}

/// Mints a new job-scoped `shld_` debug token from the browser UI.
#[treat::rpc(browser)]
pub async fn mint_job_debug_token(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
    label: Option<String>,
    ttl_secs: Option<i64>,
    can_promote_scratch: Option<bool>,
) -> ApiResult<CreatedDebugToken> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let caller = DebugCaller::User(viewer.user().clone());
    mint_debug_token(
        state,
        &caller,
        &project_path,
        job_id,
        MintDebugTokenRequest {
            label: label.unwrap_or_default(),
            ttl_secs,
            can_promote_scratch,
        },
    )
    .await
}

/// Revokes a job-scoped `shld_` debug token from the browser UI.
#[treat::rpc(browser)]
pub async fn revoke_job_debug_token(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
    token_id: String,
) -> ApiResult<bool> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let caller = DebugCaller::User(viewer.user().clone());
    revoke_debug_token(state, &caller, &project_path, job_id, &token_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::entities::project as project_entity;
    use crate::server::enums::ProjectVisibility;
    use crate::server::project::Limits;
    use crate::tests::{TestStore, insert_user};
    use sea_orm::ActiveModelTrait as _;
    use sea_orm::ActiveValue::Set;

    async fn setup_project_and_job(store: &TestStore) -> (AppState, user::Model, ProjectPath, i64) {
        let state = store.state(Limits::default()).await;
        let alice = insert_user(&state, "alice", false).await;
        let path = ProjectPath::parse("alice/demo").unwrap();
        let pid = ProjectId::new();
        project_entity::ActiveModel {
            id: Set(pid.clone()),
            path: Set(path.as_str().to_owned()),
            name: Set("demo".to_owned()),
            description: Set(String::new()),
            visibility: Set(ProjectVisibility::Private),
            trunk_merge_role: Set(ProjectRole::Maintainer),
            owner_id: Set(Some(alice.id.clone())),
            default_bookmark: Set("main".to_owned()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(&state.db)
        .await
        .unwrap();

        let graph = serde_json::json!({
            "summary": { "total": 1, "running": 0, "succeeded": 0, "failed": 1, "substituted": 0, "truncatedNodes": false },
            "nodes": [{
                "id": 1,
                "parentId": null,
                "kind": "build",
                "label": "demo-0.1.0",
                "drvPath": "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-0.1.0.drv",
                "phase": "checkPhase",
                "status": "failed",
                "startedMs": 100,
                "elapsedMs": 2400,
                "logLines": ["running tests", "error: assertion failed"],
                "logTruncated": false
            }],
            "diagnostics": ["error: builder for '/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-0.1.0.drv' failed with exit code 1"]
        });

        state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, log, build_graph, target_system)
                 VALUES (?, 'scratch', 'scratch:1', '0123456789abcdef0123456789abcdef01234567', 'failed', 'check failed\n', ?, 'x86_64-linux')",
                [pid.as_str().into(), graph.to_string().into()],
            ))
            .await
            .unwrap();
        let job_id: i64 = state
            .db
            .query_one_raw(statement("SELECT MAX(id) FROM sandbox_jobs", []))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();

        (state, alice, path, job_id)
    }

    #[tokio::test]
    async fn debug_token_scoping_revocation_and_failure_context() {
        let store = TestStore::new().await;
        let (state, alice, path, job_id) = setup_project_and_job(&store).await;
        let user_caller = DebugCaller::User(alice.clone());

        let created = mint_debug_token(
            &state,
            &user_caller,
            &path,
            job_id,
            MintDebugTokenRequest {
                label: "claude-agent".into(),
                ttl_secs: Some(3600),
                can_promote_scratch: Some(true),
            },
        )
        .await
        .unwrap();
        assert!(created.token.starts_with("shld_"));

        let verified = verify_debug_token(&state, &created.token).await.unwrap();
        assert_eq!(verified.job_id, job_id);
        assert!(verified.can_promote_scratch);

        // Token can read its own job's failure context.
        let tok_caller = DebugCaller::DebugToken(verified.clone());
        let ctx = get_failure_context(&state, &tok_caller, &path, job_id)
            .await
            .unwrap();
        assert_eq!(ctx.job_id, job_id);
        assert_eq!(ctx.failed_drvs.len(), 1);
        assert_eq!(ctx.failed_drvs[0].phase.as_deref(), Some("checkPhase"));

        // Token cannot access another job_id.
        let other = get_failure_context(&state, &tok_caller, &path, job_id + 1).await;
        assert!(other.is_err());

        // Token cannot mint another debug token.
        let nested = mint_debug_token(
            &state,
            &tok_caller,
            &path,
            job_id,
            MintDebugTokenRequest::default(),
        )
        .await;
        assert!(nested.is_err());

        // Revocation invalidates the token immediately.
        assert!(
            revoke_debug_token(&state, &user_caller, &path, job_id, &created.id)
                .await
                .unwrap()
        );
        assert!(verify_debug_token(&state, &created.token).await.is_err());
    }

    #[tokio::test]
    async fn snapshot_purging_enforces_expiry_and_disk_cap() {
        let store = TestStore::new().await;
        let (state, _alice, _path, job_id) = setup_project_and_job(&store).await;
        let project_id: String = state
            .db
            .query_one_raw(statement(
                "SELECT project_id FROM sandbox_jobs WHERE id = ?",
                [job_id.into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();

        let snap1 = state.data_dir.join("debug-snapshots/101");
        let snap2 = state.data_dir.join("debug-snapshots/102");
        let snap3 = state.data_dir.join("debug-snapshots/103");
        for d in [&snap1, &snap2, &snap3] {
            std::fs::create_dir_all(d).unwrap();
        }
        let now = now_millis();

        // snap1: expired; snap2: 3 GiB (oldest live); snap3: 2 GiB (newest live) -> snap1 expired + snap2 LRU-evicted!
        for (jid, dir, size, created, expires) in [
            (101i64, &snap1, 100i64, now - 10_000, now - 1),
            (102i64, &snap2, 3i64 << 30, now - 5_000, now + 60_000),
            (103i64, &snap3, 2i64 << 30, now - 1_000, now + 60_000),
        ] {
            state
                .db
                .execute_raw(statement(
                    "INSERT INTO ci_debug_snapshots
                         (job_id, project_id, commit_id, system, snapshot_dir, size_bytes, created_at, expires_at)
                     VALUES (?, ?, 'deadbeef', 'x86_64-linux', ?, ?, ?, ?)",
                    [
                        jid.into(),
                        project_id.as_str().into(),
                        dir.to_string_lossy().into_owned().into(),
                        size.into(),
                        created.into(),
                        expires.into(),
                    ],
                ))
                .await
                .unwrap();
        }

        let removed = purge_snapshots(&state.db, &state.data_dir, now)
            .await
            .unwrap();
        assert_eq!(removed, 2);
        assert!(!snap1.exists());
        assert!(!snap2.exists());
        assert!(snap3.exists());
    }
}
