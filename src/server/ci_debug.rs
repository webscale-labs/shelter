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
//! - Whoever debugs a job reads all of its sources and output, so every request, and every ten
//!   seconds each one that goes on, passes [`authorize`]: for a token, as the user who minted it.
//!
//! The live sessions are in [`sessions`]. This module has what they need besides a VM.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64_URL;
use chrono::{DateTime, Utc};
use futures::future::{BoxFuture, Shared};
use parking_lot::Mutex;
use sea_orm::{
    ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult,
    QueryFilter as _,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use treat::axum::Json;
use treat::axum::extract::ws::WebSocketUpgrade;
use treat::axum::http::{HeaderMap, Method, StatusCode};
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::api::QueryPairs;
use crate::server::auth::{self, Credential, SignedIn, Visitor};
use crate::server::ci::{CheckStatus, guest};
use crate::server::ci_automation;
use crate::server::ci_graph::{BuildGraph, BuildNodeStatus};
use crate::server::ci_options::DebugOptions;
use crate::server::ci_shelter_pins;
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_drv_diff::DrvDiff;
use crate::server::project_data::ProjectFiles;
use crate::server::projects::{can_maintain, role_of};
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) use super::ci_debug_sessions as sessions;

/// Elsewhere there is no sandbox, so no session can start.
#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
pub(crate) mod sessions {
    use super::*;

    pub(crate) enum Session {}

    fn unavailable<T>() -> ApiResult<T> {
        Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            "Debug VMs require a server on x86_64 or aarch64 Linux",
        ))
    }

    pub(crate) async fn open(
        _: &AppState,
        _: &DebugCaller,
        _: &ProjectPath,
        _: i64,
    ) -> ApiResult<DebugSessionSummary> {
        unavailable()
    }

    pub(crate) async fn list(
        _: &AppState,
        _: &DebugCaller,
        _: &ProjectPath,
        _: i64,
    ) -> ApiResult<Vec<DebugSessionSummary>> {
        Ok(Vec::new())
    }

    pub(crate) async fn call(
        _: &AppState,
        _: &DebugCaller,
        _: &ProjectPath,
        _: i64,
        _: &str,
        _: SessionRequest,
    ) -> ApiResult<serde_json::Value> {
        unavailable()
    }

    pub(crate) async fn exec_events(
        _: &AppState,
        _: &DebugCaller,
        _: &ProjectPath,
        _: i64,
        _: &str,
        _: ExecRequestBody,
    ) -> ApiResult<Response> {
        unavailable()
    }

    pub(crate) async fn attach_terminal(
        _: &AppState,
        _: &DebugCaller,
        _: &ProjectPath,
        _: i64,
        _: &str,
        _: &QueryPairs,
        _: Option<WebSocketUpgrade>,
    ) -> ApiResult<Response> {
        unavailable()
    }

    pub(crate) async fn reap(_: &AppState) {}

    pub(crate) fn close_job(_: &AppState, _: i64) -> Vec<tokio::task::JoinHandle<()>> {
        Vec::new()
    }

    impl DebugHub {
        pub(super) fn checkpoint_bytes(&self) -> u64 {
            0
        }
    }
}

/// Default `shld_` token TTL (2 hours).
pub const DEFAULT_TOKEN_TTL_SECS: i64 = 2 * 3600;
/// Maximum `shld_` token TTL (24 hours).
pub const MAX_TOKEN_TTL_SECS: i64 = 24 * 3600;
/// Maximum log tail bytes returned in `failure-context` (16 KiB).
const MAX_FAILURE_LOG_TAIL_BYTES: usize = 16 << 10;
/// The most derivation diffs in `failure-context`.
const MAX_FAILURE_DRV_DIFFS: usize = 8;
/// How often a command or terminal that goes on checks that its caller may still use it.
const RECHECK_ACCESS: Duration = Duration::from_secs(10);
const JANITOR_INTERVAL: Duration = Duration::from_secs(30);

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
    /// A user, with the session or token of the request.
    User(user::Model, Option<Credential>),
    DebugToken(DebugTokenIdentity),
}

impl DebugCaller {
    pub fn user(&self) -> &user::Model {
        match self {
            Self::User(u, _) => u,
            Self::DebugToken(t) => &t.created_by,
        }
    }

    pub fn token_id(&self) -> Option<&str> {
        match self {
            Self::User(..) => None,
            Self::DebugToken(t) => Some(&t.token_id),
        }
    }

    pub fn can_promote_scratch(&self) -> bool {
        match self {
            Self::User(..) => true,
            Self::DebugToken(t) => t.can_promote_scratch,
        }
    }
}

/// The live debug VMs, what they take, and which failure snapshots are in use.
#[derive(Clone)]
pub struct DebugHub {
    pub(super) inner: Arc<Hub>,
}

pub(super) struct Hub {
    options: DebugOptions,
    pub(super) state: Mutex<HubState>,
    /// The sessions that are starting, so that a caller who asks again waits for the same one.
    /// Locked before `state`.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) starting: Mutex<HashMap<StartKey, Starting>>,
    /// Held while a session saves a checkpoint, so that two can't both take the last disk space.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(super) checkpointing: tokio::sync::Mutex<()>,
    /// Told when a token was revoked, so that what it started ends at once.
    revoked: tokio::sync::Notify,
}

/// Who starts a session, and for which job. Each token gets one of its own.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct StartKey {
    pub(super) user: UserId,
    pub(super) token: Option<String>,
    pub(super) job_id: i64,
}

pub(super) type Starting = Shared<BoxFuture<'static, ApiResult<DebugSessionSummary>>>;

#[derive(Default)]
pub(super) struct HubState {
    /// By session ID, until the VM is gone.
    pub(super) sessions: HashMap<String, Arc<sessions::Session>>,
    /// How many VMs of each user run, start, or have not ended yet.
    slots: HashMap<UserId, usize>,
    /// By job ID.
    pub(super) snapshots: HashMap<i64, SnapshotUse>,
}

#[derive(Clone, Copy)]
pub(super) enum SnapshotUse {
    /// By this many sessions, which can go back to it.
    Read(usize),
    /// It is written or deleted.
    Write,
}

/// A place for one VM of a user. It is free again when this is dropped, so it goes with the VM.
pub(super) struct Slot {
    hub: std::sync::Weak<Hub>,
    user: UserId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let slots = &mut hub.state.lock().slots;
        if let Some(count) = slots.get_mut(&self.user) {
            *count -= 1;
            if *count == 0 {
                slots.remove(&self.user);
            }
        }
    }
}

/// Keeps others from writing or deleting a snapshot, or from using it at all.
pub(super) struct SnapshotGuard {
    hub: std::sync::Weak<Hub>,
    job_id: i64,
}

impl Drop for SnapshotGuard {
    fn drop(&mut self) {
        let Some(hub) = self.hub.upgrade() else {
            return;
        };
        let snapshots = &mut hub.state.lock().snapshots;
        match snapshots.get_mut(&self.job_id) {
            Some(SnapshotUse::Read(count)) if *count > 1 => *count -= 1,
            _ => {
                snapshots.remove(&self.job_id);
            }
        }
    }
}

/// Why [`DebugHub::reserve`] has no place.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NoSlot {
    Server,
    User,
}

impl DebugHub {
    /// Checks at once whether those who use a debug VM still may, as after a revoked token.
    pub(crate) fn recheck_access(&self) {
        self.inner.revoked.notify_waiters();
    }

    pub fn new(options: DebugOptions) -> Self {
        Self {
            inner: Arc::new(Hub {
                options,
                state: Mutex::default(),
                starting: Mutex::default(),
                checkpointing: tokio::sync::Mutex::default(),
                revoked: tokio::sync::Notify::new(),
            }),
        }
    }

    pub(super) fn options(&self) -> &DebugOptions {
        &self.inner.options
    }

    pub(super) fn snapshot_budget(&self) -> u64 {
        self.options().ci_debug_snapshot_mib.saturating_mul(1 << 20)
    }

    /// Takes a place for a VM of `user` before it starts.
    pub(super) fn reserve(&self, user: &UserId) -> Result<Slot, NoSlot> {
        let slots = &mut self.inner.state.lock().slots;
        if slots.values().sum::<usize>() >= self.options().ci_debug_sessions {
            return Err(NoSlot::Server);
        }
        let own = slots.entry(user.clone()).or_default();
        if *own >= self.options().ci_debug_sessions_per_user {
            return Err(NoSlot::User);
        }
        *own += 1;
        Ok(Slot {
            hub: Arc::downgrade(&self.inner),
            user: user.clone(),
        })
    }

    /// Keeps the snapshot of `job_id` as it is, unless it is being written or deleted.
    pub(super) fn read_snapshot(&self, job_id: i64) -> Option<SnapshotGuard> {
        let snapshots = &mut self.inner.state.lock().snapshots;
        match snapshots.entry(job_id).or_insert(SnapshotUse::Read(0)) {
            SnapshotUse::Read(count) => *count += 1,
            SnapshotUse::Write => return None,
        }
        Some(self.snapshot_guard(job_id))
    }

    /// Gives the snapshot of `job_id` to the caller alone, unless anyone uses it.
    fn write_snapshot(&self, job_id: i64) -> Option<SnapshotGuard> {
        let snapshots = &mut self.inner.state.lock().snapshots;
        if snapshots.contains_key(&job_id) {
            return None;
        }
        snapshots.insert(job_id, SnapshotUse::Write);
        Some(self.snapshot_guard(job_id))
    }

    fn snapshot_guard(&self, job_id: i64) -> SnapshotGuard {
        SnapshotGuard {
            hub: Arc::downgrade(&self.inner),
            job_id,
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
             expires_at INTEGER NOT NULL,
             last_used_at INTEGER NOT NULL DEFAULT 0
         )",
        [],
    ))
    .await?;
    add_counter(db, "ci_debug_snapshots", "last_used_at").await?;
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
             terminal_count INTEGER NOT NULL DEFAULT 0,
             promoted_scratch_id INTEGER,
             created_at INTEGER NOT NULL,
             last_activity_at INTEGER NOT NULL,
             ended_at INTEGER
         )",
        [],
    ))
    .await?;
    add_counter(db, "ci_debug_sessions", "terminal_count").await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS ci_debug_sessions_job
         ON ci_debug_sessions (project_id, job_id, created_at)",
        [],
    ))
    .await?;
    Ok(())
}

/// Adds the integer `column`, 0 in every row, to `table` of an older database that lacks it.
async fn add_counter(db: &DatabaseConnection, table: &str, column: &str) -> Result<(), DbErr> {
    let present = db
        .query_one_raw(statement(
            "SELECT 1 FROM pragma_table_info(?) WHERE name = ?",
            [table.into(), column.into()],
        ))
        .await?;
    if present.is_none() {
        let sql = format!("ALTER TABLE {table} ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0");
        db.execute_raw(statement(&sql, [])).await?;
    }
    Ok(())
}

/// Ends debug VMs that are idle, too old, or no longer their user's to use, and deletes failure
/// snapshots that expired, exceed the disk budget, or belong to nothing any more.
pub fn spawn_janitor(state: AppState) {
    state.background.clone().spawn(async move {
        // The VMs of the server that started these sessions ended with it.
        let interrupted = state
            .db
            .execute_raw(statement(
                "UPDATE ci_debug_sessions SET status = 'interrupted', ended_at = ?
                 WHERE status = 'active'",
                [now_millis().into()],
            ))
            .await;
        if let Err(err) = interrupted {
            tracing::warn!(%err, "could not end the debug sessions of an earlier server");
        }
        state.background.clone().every(JANITOR_INTERVAL, move || {
            let state = state.clone();
            async move {
                sessions::reap(&state).await;
                if let Err(err) = purge_snapshots(&state, now_millis()).await {
                    tracing::warn!(%err, "could not purge the debug snapshots");
                }
            }
        });
    });
}

/// Captures a failure snapshot for `job_id` before the CI VM closes, storing it under
/// `<data_dir>/debug-snapshots/<project_id>/<job_id>/`, if the disk budget has room for it.
pub(crate) async fn capture_failure_snapshot(
    state: &AppState,
    job_id: i64,
    project_id: &ProjectId,
    commit_id: &str,
    system: &str,
    vm: &guest::PreparedGuest,
    build_graph_json: Option<&str>,
) {
    let budget = state.debug_hub.snapshot_budget();
    if budget == 0 {
        return;
    }
    let Some(guard) = state.debug_hub.write_snapshot(job_id) else {
        tracing::warn!(
            job_id,
            "a debug session uses the snapshot of an earlier run of the job"
        );
        return;
    };
    let dest = ProjectFiles::DebugSnapshots
        .dir(&state.data_dir, project_id)
        .join(job_id.to_string());
    let captured = async {
        let Some(meta) = guest::capture_debug_snapshot(vm, &dest).await? else {
            return Ok(()); // Unsupported arch (e.g. aarch64)
        };
        anyhow::ensure!(
            meta.size_bytes <= budget,
            "it takes {} MiB, more than --ci-debug-snapshot-mib ({}) allows, so debug VMs of this \
             job will boot from its commit",
            meta.size_bytes >> 20,
            budget >> 20
        );
        let now = now_millis();
        let ttl = i64::try_from(state.debug_hub.options().ci_debug_snapshot_secs)? * 1000;
        let failed_drvs = extract_failed_drvs(build_graph_json);
        state
            .db
            .execute_raw(statement(
                "INSERT INTO ci_debug_snapshots
                     (job_id, project_id, commit_id, system, snapshot_dir, failed_drvs_json, build_dirs_json, size_bytes, created_at, last_used_at, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (job_id) DO UPDATE SET
                     project_id = excluded.project_id,
                     commit_id = excluded.commit_id,
                     system = excluded.system,
                     snapshot_dir = excluded.snapshot_dir,
                     failed_drvs_json = excluded.failed_drvs_json,
                     build_dirs_json = excluded.build_dirs_json,
                     size_bytes = excluded.size_bytes,
                     created_at = excluded.created_at,
                     last_used_at = excluded.last_used_at,
                     expires_at = excluded.expires_at",
                [
                    job_id.into(),
                    project_id.as_str().into(),
                    commit_id.into(),
                    system.into(),
                    dest.to_string_lossy().into_owned().into(),
                    serde_json::to_string(&failed_drvs)?.into(),
                    serde_json::to_string(&meta.build_dirs)?.into(),
                    i64::try_from(meta.size_bytes)?.into(),
                    now.into(),
                    now.into(),
                    now.saturating_add(ttl).into(),
                ],
            ))
            .await?;
        anyhow::Ok(())
    }
    .await;
    if let Err(err) = captured {
        tracing::warn!(
            job_id,
            err = format!("{err:#}"),
            "kept no snapshot of a failed build"
        );
        // Also the record of an earlier run's, whose files are gone.
        if let Err(err) = remove_snapshot(&state.db, job_id, dest).await {
            tracing::warn!(job_id, %err, "could not forget a debug snapshot");
        }
    }
    drop(guard);
    if let Err(err) = purge_snapshots(state, now_millis()).await {
        tracing::warn!(%err, "could not purge the debug snapshots");
    }
}

/// Deletes the snapshot of `job_id`: its record first, since a directory without one is found later.
async fn remove_snapshot(db: &DatabaseConnection, job_id: i64, dir: PathBuf) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "DELETE FROM ci_debug_snapshots WHERE job_id = ?",
        [job_id.into()],
    ))
    .await?;
    remove_dir(dir).await;
    Ok(())
}

/// Ends the debug VMs of `job_id`, whose row is gone, and deletes its snapshot. It waits for neither
/// VM: their snapshot goes once they have ended.
pub(super) async fn forget_job(state: &AppState, job_id: i64) -> Result<(), DbErr> {
    let closing = sessions::close_job(state, job_id);
    // Ends what their users still run in them.
    state.debug_hub.recheck_access();
    if closing.is_empty() {
        return delete_snapshot(state, job_id).await;
    }
    let state = state.clone();
    tokio::spawn(async move {
        futures::future::join_all(closing).await;
        if let Err(err) = delete_snapshot(&state, job_id).await {
            tracing::warn!(job_id, %err, "could not delete the snapshot of a deleted job");
        }
    });
    Ok(())
}

/// Deletes the snapshot of `job_id`, unless someone uses it: [`purge_snapshots`] finds it later.
async fn delete_snapshot(state: &AppState, job_id: i64) -> Result<(), DbErr> {
    let Some(_guard) = state.debug_hub.write_snapshot(job_id) else {
        return Ok(());
    };
    let row = state
        .db
        .query_one_raw(statement(
            "SELECT snapshot_dir FROM ci_debug_snapshots WHERE job_id = ?",
            [job_id.into()],
        ))
        .await?;
    match row {
        Some(row) => {
            let dir: String = row.try_get_by_index(0)?;
            remove_snapshot(&state.db, job_id, dir.into()).await
        }
        None => Ok(()),
    }
}

/// Deletes `dir`, which may hold gigabytes, off the async threads.
async fn remove_dir(dir: PathBuf) {
    let removed = tokio::task::spawn_blocking(move || match std::fs::remove_dir_all(&dir) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(%err, dir = %dir.display(), "could not delete a debug snapshot");
        }
        _ => {}
    });
    let _ = removed.await;
}

/// Removes failure snapshots that expired or whose job is gone, then the least recently used ones until those left and the
/// checkpoints of live sessions fit the disk budget, and then directories without a record. A
/// snapshot that a session uses stays. Gives how many it removed.
pub async fn purge_snapshots(state: &AppState, now_ms: i64) -> Result<u64, DbErr> {
    #[derive(FromQueryResult)]
    struct Row {
        job_id: i64,
        snapshot_dir: String,
        size_bytes: i64,
        expired: bool,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT job_id, snapshot_dir, size_bytes,
                expires_at <= ?
                    OR NOT EXISTS (SELECT 1 FROM sandbox_jobs j WHERE j.id = s.job_id) AS expired
         FROM ci_debug_snapshots s
         ORDER BY max(last_used_at, created_at), job_id",
        [now_ms.into()],
    ))
    .all(&state.db)
    .await?;
    let budget = state.debug_hub.snapshot_budget();
    let size = |row: &Row| u64::try_from(row.size_bytes).unwrap_or(0);
    let mut total = rows.iter().map(size).sum::<u64>() + state.debug_hub.checkpoint_bytes();
    let mut removed = 0;
    let (expired, live): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.expired);
    let expired_count = expired.len();
    for (index, row) in expired.iter().chain(&live).enumerate() {
        if index >= expired_count && total <= budget {
            break;
        }
        let Some(_guard) = state.debug_hub.write_snapshot(row.job_id) else {
            continue;
        };
        remove_snapshot(&state.db, row.job_id, PathBuf::from(&row.snapshot_dir)).await?;
        total = total.saturating_sub(size(row));
        removed += 1;
    }

    let root = ProjectFiles::DebugSnapshots.root(&state.data_dir);
    let listed = tokio::task::spawn_blocking(move || snapshot_dirs(&root)).await;
    let dirs = match listed.map_err(std::io::Error::other).flatten() {
        Ok(dirs) => dirs,
        Err(err) => {
            tracing::warn!(%err, "could not list the debug snapshots");
            return Ok(removed);
        }
    };
    for (job_id, dir) in dirs {
        // Whoever uses it may be about to record it.
        let Some(_guard) = state.debug_hub.write_snapshot(job_id) else {
            continue;
        };
        let recorded = state
            .db
            .query_one_raw(statement(
                "SELECT 1 FROM ci_debug_snapshots WHERE job_id = ?",
                [job_id.into()],
            ))
            .await?;
        if recorded.is_none() {
            remove_dir(dir).await;
            removed += 1;
        }
    }
    Ok(removed)
}

/// The snapshots in the directories of all projects below `root`, by job.
fn snapshot_dirs(root: &Path) -> std::io::Result<Vec<(i64, PathBuf)>> {
    let list = |dir: &Path| match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| Ok(entry?.path()))
            .collect::<std::io::Result<Vec<_>>>(),
        // Deleted with its project, or not a directory.
        Err(err) => match err.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => Ok(Vec::new()),
            _ => Err(err),
        },
    };
    let mut dirs = Vec::new();
    for project in list(root)? {
        for dir in list(&project)? {
            let job_id = dir.file_name().and_then(|name| name.to_str()?.parse().ok());
            if let Some(job_id) = job_id {
                dirs.push((job_id, dir));
            }
        }
    }
    Ok(dirs)
}

fn extract_failed_drvs(build_graph_json: Option<&str>) -> Vec<String> {
    let graph = build_graph_json.and_then(|json| BuildGraph::parse(json).ok());
    graph.as_ref().map(failed_nodes).unwrap_or_default()
}

pub(super) fn failed_nodes(graph: &BuildGraph) -> Vec<String> {
    let failed = graph.nodes.iter();
    failed
        .filter(|node| node.status == BuildNodeStatus::Failed)
        .filter_map(|node| node.drv_path.clone())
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
        return Err(refused_token(
            "invalid_debug_token",
            "Malformed job-scoped debug token",
        ));
    }

    #[derive(FromQueryResult)]
    struct Row {
        id: String,
        project_id: ProjectId,
        job_id: i64,
        created_by_user_id: UserId,
        can_promote_scratch: i64,
    }
    let row = Row::find_by_statement(statement(
        "SELECT id, project_id, job_id, created_by_user_id, can_promote_scratch
         FROM ci_debug_tokens
         WHERE token_hash = ?",
        [hash_debug_token(raw).into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| refused_token("invalid_debug_token", "Debug token is invalid or unknown"))?;
    check_token(&state.db, &row.id).await?;

    let created_by = auth::active_user(state, &row.created_by_user_id).await?;
    state
        .db
        .execute_raw(statement(
            "UPDATE ci_debug_tokens SET last_used_at = ? WHERE id = ?",
            [now_millis().into(), row.id.as_str().into()],
        ))
        .await?;

    Ok(DebugTokenIdentity {
        token_id: row.id,
        created_by,
        project_id: row.project_id,
        job_id: row.job_id,
        can_promote_scratch: row.can_promote_scratch != 0,
    })
}

fn refused_token(code: &'static str, message: &str) -> ApiError {
    ApiError::new(StatusCode::UNAUTHORIZED, code, message)
}

/// Refuses the token `id` if it was revoked or has expired.
async fn check_token(db: &DatabaseConnection, id: &str) -> ApiResult<()> {
    #[derive(FromQueryResult)]
    struct Row {
        expires_at: i64,
        revoked_at: Option<i64>,
    }
    let row = Row::find_by_statement(statement(
        "SELECT expires_at, revoked_at FROM ci_debug_tokens WHERE id = ?",
        [id.into()],
    ))
    .one(db)
    .await?;
    match row {
        Some(row) if row.revoked_at.is_none() && row.expires_at > now_millis() => Ok(()),
        Some(row) if row.revoked_at.is_none() => Err(refused_token(
            "expired_debug_token",
            "Debug token has expired",
        )),
        _ => Err(refused_token(
            "revoked_debug_token",
            "Debug token has been revoked",
        )),
    }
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

/// Whether the caller may debug a CI job, and if so, how.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct JobDebugInfo {
    /// `None` for someone who may not debug the job, or if there is no such job: they learn nothing.
    pub details: Option<JobDebugDetails>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct JobDebugDetails {
    pub job_id: i64,
    pub kind: String,
    pub status: String,
    pub commit_id: String,
    /// Why no debug VM can start for the job on this server.
    pub vm_unavailable: Option<String>,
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
    /// For a job that recorded them, how its outputs differ from those of `before_commit`.
    pub changes_summary: Option<serde_json::Value>,
    /// Why derivations differ from those of the base, the failed ones first. Null if they could not
    /// be compared, or the caller may not see the output of `before_commit`.
    pub drv_diffs: Option<Vec<DrvDiff>>,
    pub hint: String,
}

/// A live debug VM, as its user sees it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugSessionSummary {
    pub session_id: String,
    pub job_id: i64,
    pub project_path: String,
    /// `snapshot` if it goes on where the failed build ended, or `cold_boot`.
    pub mode: String,
    /// `active`, or `closing` until its VM is gone.
    pub status: String,
    pub failed_drvs: Vec<String>,
    /// What failed builds left behind, the newest first.
    pub build_dirs: Vec<String>,
    pub checkpoints: Vec<String>,
    pub workspace: String,
    pub effect_dry_run: bool,
    /// Runs the failed effect of `workspace` in the VM, which has no network, with what a dry run gets
    /// for the secrets. Empty if the job ran no effect.
    pub effect_command: Vec<String>,
    /// What a cold boot says about the build inputs that it fetched.
    pub preparation_log: String,
    pub created_at: DateTime<Utc>,
    /// When it ends if nobody uses it until then.
    pub idle_expires_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// What a session can be asked for, by REST and MCP. The answers are JSON objects.
pub(crate) enum SessionRequest {
    Exec(ExecRequestBody),
    ReadFile(String),
    WriteFile(String, WriteFileBody),
    DeleteFile(String),
    ListDir(String),
    Rebuild(RebuildBody),
    Checkpoint,
    Reset(ResetBody),
    Diff,
    Promote(PromoteBody),
    Close,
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

#[derive(Clone, Debug, Deserialize)]
pub struct WriteFileBody {
    pub content: String,
    /// `utf8`, the default, or `base64`.
    pub encoding: Option<String>,
    pub mode: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct RebuildBody {
    #[serde(default)]
    pub targets: Vec<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ResetBody {
    pub checkpoint_id: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct PromoteBody {
    pub description: Option<String>,
    #[serde(default)]
    pub run_effects: bool,
}

// =============================================================================
// Authorization & Job Lookup
// =============================================================================

#[derive(FromQueryResult)]
pub(super) struct JobRow {
    pub(super) id: i64,
    pub(super) kind: String,
    pub(super) commit_id: String,
    pub(super) bookmark: Option<String>,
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
pub(super) struct SnapshotRow {
    pub(super) snapshot_dir: String,
    failed_drvs_json: String,
    build_dirs_json: String,
    expires_at: i64,
}

async fn load_job(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    job_id: i64,
) -> Result<Option<JobRow>, DbErr> {
    JobRow::find_by_statement(statement(
        "SELECT id, kind, commit_id, bookmark, before_commit, proposal_id, proposal_number,
                status, log, build_graph, changes, target_system
         FROM sandbox_jobs
         WHERE id = ? AND project_id = ?",
        [job_id.into(), project_id.as_str().into()],
    ))
    .one(db)
    .await
}

fn job_not_found(job_id: i64) -> ApiError {
    ApiError::not_found("job_not_found", format!("No CI job #{job_id} in project"))
}

/// The job `job_id` of `project`, which `caller` may read, if they may debug it: a contributor, or
/// for a scratch run its owner or a maintainer, who also may see the output of its commit. A
/// `shld_` token serves its own job only, and no more than the user who minted it may do now.
async fn authorize(
    state: &AppState,
    caller: &DebugCaller,
    project: &project::Model,
    job_id: i64,
) -> ApiResult<JobRow> {
    if let DebugCaller::DebugToken(token) = caller
        && (token.project_id != project.id || token.job_id != job_id)
    {
        return Err(wrong_token_scope());
    }
    let user = caller.user();
    let job = load_job(&state.db, &project.id, job_id)
        .await?
        .ok_or_else(|| job_not_found(job_id))?;
    if job.kind == "scratch" {
        // As the scratch page: others don't learn that there is such a run.
        let owned = state
            .db
            .query_one_raw(statement(
                "SELECT 1 FROM shelter_scratch_runs WHERE job_id = ? AND user_id = ? LIMIT 1",
                [job_id.into(), user.id.as_str().into()],
            ))
            .await?;
        if owned.is_none() && !can_maintain(&state.db, &project.id, user).await? {
            return Err(job_not_found(job_id));
        }
    } else if role_of(&state.db, &project.id, user).await?.is_none() {
        return Err(ApiError::forbidden(
            "Collaborator access is required to debug this CI job",
        ));
    }
    ci_shelter_pins::require_ci_output(state, Some(&user.id), &project.id, &job.commit_id).await?;
    Ok(job)
}

fn wrong_token_scope() -> ApiError {
    ApiError::forbidden("Debug token is scoped to a different project or CI job")
}

/// [`authorize`] for the project at `path`.
pub(super) async fn authorize_path(
    state: &AppState,
    caller: &DebugCaller,
    path: &ProjectPath,
    job_id: i64,
) -> ApiResult<(project::Model, JobRow)> {
    let project = access::readable(&state.db, &caller.user().id, path.as_str()).await?;
    let job = authorize(state, caller, &project, job_id).await?;
    Ok((project, job))
}

/// [`authorize_path`] for what a token can't do: manage tokens.
async fn authorize_user(
    state: &AppState,
    caller: &DebugCaller,
    path: &ProjectPath,
    job_id: i64,
) -> ApiResult<(project::Model, JobRow)> {
    if matches!(caller, DebugCaller::DebugToken(_)) {
        return Err(ApiError::forbidden(
            "Job-scoped debug tokens cannot mint or manage other debug tokens",
        ));
    }
    authorize_path(state, caller, path, job_id).await
}

/// Checks all again that let `caller` debug the job, wherever its project is now.
pub(super) async fn recheck(
    state: &AppState,
    caller: &DebugCaller,
    project: &ProjectId,
    job_id: i64,
) -> ApiResult<()> {
    match caller {
        DebugCaller::User(_, Some(credential)) => credential.check(state).await?,
        DebugCaller::User(_, None) => {}
        DebugCaller::DebugToken(token) => check_token(&state.db, &token.token_id).await?,
    }
    let user = auth::active_user(state, &caller.user().id).await?;
    let project = project::Entity::find_by_id(project.clone())
        .filter(access::readable_by(&user.id))
        .one(&state.db)
        .await?
        .ok_or_else(|| job_not_found(job_id))?;
    let caller = match caller {
        DebugCaller::User(..) => DebugCaller::User(user, None),
        DebugCaller::DebugToken(token) => DebugCaller::DebugToken(DebugTokenIdentity {
            created_by: user,
            ..token.clone()
        }),
    };
    authorize(state, &caller, &project, job_id).await?;
    Ok(())
}

/// Waits until `caller` may no longer debug the job, or that can't be told, and gives the reason.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) async fn access_ends(
    state: &AppState,
    caller: &DebugCaller,
    project: &ProjectId,
    job_id: i64,
) -> ApiError {
    loop {
        tokio::select! {
            () = tokio::time::sleep(RECHECK_ACCESS) => {}
            () = state.debug_hub.inner.revoked.notified() => {}
        }
        if let Err(error) = recheck(state, caller, project, job_id).await {
            return error;
        }
    }
}

/// The snapshot of the failure of `job` in `project`, if there still is one.
pub(super) async fn load_snapshot(
    state: &AppState,
    project: &ProjectId,
    job: &JobRow,
) -> Result<Option<SnapshotRow>, DbErr> {
    let row = SnapshotRow::find_by_statement(statement(
        "SELECT snapshot_dir, failed_drvs_json, build_dirs_json, expires_at
         FROM ci_debug_snapshots
         WHERE job_id = ? AND project_id = ? AND commit_id = ? AND expires_at > ?",
        [
            job.id.into(),
            project.as_str().into(),
            job.commit_id.as_str().into(),
            now_millis().into(),
        ],
    ))
    .one(&state.db)
    .await?;
    Ok(row.filter(|row| Path::new(&row.snapshot_dir).join("meta.json").is_file()))
}

/// The log and the build graph of a job. A proposal's are with its run.
pub(super) async fn job_output(
    db: &DatabaseConnection,
    job: &JobRow,
) -> Result<(String, Option<BuildGraph>), DbErr> {
    #[derive(FromQueryResult)]
    struct Output {
        log: String,
        build_graph: Option<String>,
    }
    let mut output = Output {
        log: job.log.clone().unwrap_or_default(),
        build_graph: job.build_graph.clone(),
    };
    if job.kind == "proposal"
        && let Some(proposal_id) = job.proposal_id.as_deref()
        && let Some(run) = Output::find_by_statement(statement(
            "SELECT log, build_graph FROM proposal_ci_runs WHERE proposal_id = ? AND commit_id = ?",
            [proposal_id.into(), job.commit_id.as_str().into()],
        ))
        .one(db)
        .await?
    {
        if output.log.is_empty() {
            output.log = run.log;
        }
        output.build_graph = output.build_graph.or(run.build_graph);
    }
    let graph = output
        .build_graph
        .and_then(|json| BuildGraph::parse(&json).ok());
    Ok((output.log, graph))
}

/// The derivations that failed, by the build graph, or else by the snapshot's record.
pub(super) fn failed_drvs(
    graph: Option<&BuildGraph>,
    snapshot: Option<&SnapshotRow>,
) -> Vec<String> {
    let failed = graph.map(failed_nodes).unwrap_or_default();
    if !failed.is_empty() {
        return failed;
    }
    snapshot
        .and_then(|row| serde_json::from_str(&row.failed_drvs_json).ok())
        .unwrap_or_default()
}

/// Why no debug VM can start for `job` here, if none can.
pub(super) fn vm_refusal(state: &AppState, job: &JobRow) -> Option<ApiError> {
    let unavailable = |message: &str| {
        Some(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "ci_unavailable",
            message,
        ))
    };
    if state.ci.is_none() {
        return unavailable("Live debug VMs require local Playpen sandbox CI on this server");
    }
    if state.debug_hub.options().ci_debug_sessions == 0 {
        return unavailable("Debug VMs are turned off on this server");
    }
    let system = ci_automation::local_system();
    if job.target_system != system {
        return Some(ApiError::conflict(
            "debug_wrong_system",
            format!(
                "The job ran on {}, and the debug VMs of this server are {system}",
                job.target_system
            ),
        ));
    }
    let failed = [
        CheckStatus::Failed,
        CheckStatus::TimedOut,
        CheckStatus::Error,
    ]
    .iter()
    .any(|status| sea_orm::ActiveEnum::to_value(status) == job.status);
    if !failed {
        return Some(ApiError::conflict(
            "job_not_failed",
            format!(
                "Only a failed CI job can be debugged; this one is {}",
                job.status
            ),
        ));
    }
    None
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
    let (project, job) = authorize_path(state, caller, project_path, job_id).await?;
    let (mut log_text, graph) = job_output(&state.db, &job).await?;
    let mut before_hidden = false;
    // The changes and the log also show the revision before, which can have other inputs.
    if let Some(before) = &job.before_commit {
        let viewer = Some(&caller.user().id);
        match ci_shelter_pins::require_ci_output(state, viewer, &project.id, before).await {
            Ok(()) => {}
            Err(refusal) if refusal.code == ci_shelter_pins::OUTPUT_HIDDEN => {
                log_text = refusal.message;
                before_hidden = true;
            }
            Err(error) => return Err(error),
        }
    }
    let snapshot = load_snapshot(state, &project.id, &job).await?;

    let mut summaries = Vec::new();
    for drv in failed_drvs(graph.as_ref(), snapshot.as_ref()) {
        summaries.push(FailedDrvSummary {
            label: drv.rsplit('/').next().unwrap_or(&drv).to_owned(),
            drv_path: Some(drv),
            phase: None,
            elapsed_ms: None,
            log_tail: Vec::new(),
        });
    }
    let mut diagnostics = Vec::new();
    if let Some(graph) = graph {
        diagnostics = graph.diagnostics;
        let failed: Vec<_> = graph
            .nodes
            .into_iter()
            .filter(|node| node.status == BuildNodeStatus::Failed)
            .map(|node| FailedDrvSummary {
                drv_path: node.drv_path,
                label: node.label,
                phase: node.phase,
                elapsed_ms: node.elapsed_ms.and_then(|v| u64::try_from(v).ok()),
                log_tail: node.log_lines[node.log_lines.len().saturating_sub(40)..].to_vec(),
            })
            .collect();
        if !failed.is_empty() {
            summaries = failed;
        }
    }

    let log_tail = if log_text.len() > MAX_FAILURE_LOG_TAIL_BYTES {
        let start = log_text.ceil_char_boundary(log_text.len() - MAX_FAILURE_LOG_TAIL_BYTES);
        format!("[Earlier log truncated]\n{}", &log_text[start..])
    } else {
        log_text
    };
    let mut hint = match (vm_refusal(state, &job), &snapshot) {
        (Some(refusal), _) => format!("No debug VM can start for this job: {}.", refusal.message),
        (None, Some(_)) => "Fast failure snapshot available. Call open_debug_vm / POST debug-sessions to attach in milliseconds, inspect build_dirs with drv_env, edit files under /workspace, verify with rebuild, then promote to a scratch run."
            .to_owned(),
        (None, None) => "No live failure snapshot. Calling open_debug_vm / POST debug-sessions will cold-boot an offline debug VM, which may take minutes, with the build inputs and /workspace ready to edit and rebuild. A failed rebuild leaves its build directory, which its answer lists in build_dirs for drv_env."
            .to_owned(),
    };
    if job.kind == "effect" {
        hint.push_str(" Its effect_command runs the failed effect of /workspace there, without a network or live secrets. Promoting runs the effect as a dry run, which records its requests.");
    }
    let drv_diffs = if before_hidden {
        None
    } else {
        drv_diffs(state, caller, &project, &job, &summaries).await
    };

    Ok(FailureContext {
        job_id: job.id,
        project_path: project.path,
        effect_dry_run: job.kind == "effect",
        changes_summary: job
            .changes
            .as_deref()
            .filter(|_| !before_hidden)
            .and_then(|changes| serde_json::from_str(changes).ok()),
        kind: job.kind,
        status: job.status,
        commit_id: job.commit_id,
        before_commit: job.before_commit,
        proposal_number: job.proposal_number,
        target_system: job.target_system,
        failed_drvs: summaries,
        diagnostics,
        log_tail,
        build_dirs: build_dirs(snapshot.as_ref()),
        snapshot_available: snapshot.is_some(),
        snapshot_expires_at: snapshot.and_then(|row| time(row.expires_at)),
        drv_diffs,
        hint,
    })
}

/// Why the derivations of the job's commit differ from those of its base: of the previous trunk
/// commit as the job recorded it, or of trunk now. `None` if there is nothing to compare, such as
/// for a commit that was not evaluated.
async fn drv_diffs(
    state: &AppState,
    caller: &DebugCaller,
    project: &project::Model,
    job: &JobRow,
    failed: &[FailedDrvSummary],
) -> Option<Vec<DrvDiff>> {
    let recorded = job
        .changes
        .as_deref()
        .and_then(|json| ci_automation::stored_changes(json).ok());
    let changes = match recorded {
        Some(changes) => changes,
        None => {
            let user = &caller.user().id;
            let (path, commit) = (&project.path, &job.commit_id);
            match ci_automation::proposal_nix_impact_inner(state, user, path, commit).await {
                Ok(impact) => impact.output_changes?,
                Err(err) => {
                    tracing::debug!(job_id = job.id, %err, "no derivation diffs for a failed job");
                    return None;
                }
            }
        }
    };
    let mut diffs: Vec<DrvDiff> = changes.into_iter().filter_map(|c| c.drv_diff).collect();
    let is_failed = |diff: &DrvDiff| {
        let mut failed = failed.iter().filter_map(|drv| drv.drv_path.as_deref());
        failed.any(|drv| drv == diff.new_drv)
    };
    diffs.sort_by_key(|diff| !is_failed(diff));
    diffs.truncate(MAX_FAILURE_DRV_DIFFS);
    Some(diffs)
}

fn build_dirs(snapshot: Option<&SnapshotRow>) -> Vec<String> {
    snapshot
        .and_then(|row| serde_json::from_str(&row.build_dirs_json).ok())
        .unwrap_or_default()
}

pub(super) fn time(millis: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(millis)
}

/// Mints a job-scoped `shld_` debug token for `(project_path, job_id)`.
pub async fn mint_debug_token(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    req: MintDebugTokenRequest,
) -> ApiResult<CreatedDebugToken> {
    let (project, job) = authorize_user(state, caller, project_path, job_id).await?;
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
    let (project, job) = authorize_user(state, caller, project_path, job_id).await?;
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
    let (project, job) = authorize_user(state, caller, project_path, job_id).await?;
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
    state.debug_hub.recheck_access();
    Ok(res.rows_affected() > 0)
}

// =============================================================================
// REST Dispatch Helper (boxed from rest.rs to keep stack frames small)
// =============================================================================

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_rest(
    state: &AppState,
    caller: &DebugCaller,
    path: &ProjectPath,
    method: &Method,
    job_id_str: &str,
    tail: &[&str],
    query: &QueryPairs,
    headers: &HeaderMap,
    ws: Option<WebSocketUpgrade>,
    body: &[u8],
) -> ApiResult<Response> {
    use crate::server::api::param;
    use crate::server::rest::from_json;

    let job_id: i64 = job_id_str
        .parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| {
            ApiError::bad_request("bad_job_id", format!("Invalid CI job ID {job_id_str:?}"))
        })?;
    let file = || {
        let path = param(query, "path").map(str::to_owned);
        path.ok_or_else(|| {
            ApiError::bad_request("missing_path", "Query parameter `path` is required")
        })
    };
    let (sid, request) = match (method, tail) {
        (&Method::GET, ["failure-context"]) => {
            let ctx = get_failure_context(state, caller, path, job_id).await?;
            return Ok(Json(ctx).into_response());
        }
        (&Method::GET, ["debug-tokens"]) => {
            let tokens = list_debug_tokens(state, caller, path, job_id).await?;
            return Ok(Json(tokens).into_response());
        }
        (&Method::POST, ["debug-tokens"]) => {
            let req: MintDebugTokenRequest = from_json(body)?;
            let created = mint_debug_token(state, caller, path, job_id, req).await?;
            return Ok((StatusCode::CREATED, Json(created)).into_response());
        }
        (&Method::DELETE, ["debug-tokens", token_id]) => {
            if !revoke_debug_token(state, caller, path, job_id, token_id).await? {
                return Err(ApiError::not_found(
                    "debug_token_not_found",
                    format!("No active debug token {token_id:?}"),
                ));
            }
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        (&Method::GET, ["debug-sessions"]) => {
            let live = sessions::list(state, caller, path, job_id).await?;
            return Ok(Json(live).into_response());
        }
        (&Method::POST, ["debug-sessions"]) => {
            let session = sessions::open(state, caller, path, job_id).await?;
            return Ok((StatusCode::CREATED, Json(session)).into_response());
        }
        (&Method::GET, ["debug-sessions", sid, "tty"]) => {
            return sessions::attach_terminal(state, caller, path, job_id, sid, query, ws).await;
        }
        (&Method::POST, ["debug-sessions", sid, "exec"]) => {
            let request = from_json(body)?;
            let accept = headers.get(treat::axum::http::header::ACCEPT);
            if accept
                .and_then(|accept| accept.to_str().ok())
                .is_some_and(|accept| accept.contains("text/event-stream"))
            {
                return sessions::exec_events(state, caller, path, job_id, sid, request).await;
            }
            (sid, SessionRequest::Exec(request))
        }
        (&Method::DELETE, ["debug-sessions", sid]) => (sid, SessionRequest::Close),
        (&Method::GET, ["debug-sessions", sid, "files"]) => {
            (sid, SessionRequest::ReadFile(file()?))
        }
        (&Method::PUT, ["debug-sessions", sid, "files"]) => {
            (sid, SessionRequest::WriteFile(file()?, from_json(body)?))
        }
        (&Method::DELETE, ["debug-sessions", sid, "files"]) => {
            (sid, SessionRequest::DeleteFile(file()?))
        }
        (&Method::GET, ["debug-sessions", sid, "list"]) => {
            let dir = param(query, "path").unwrap_or("/workspace");
            (sid, SessionRequest::ListDir(dir.to_owned()))
        }
        (&Method::POST, ["debug-sessions", sid, "rebuild"]) => {
            (sid, SessionRequest::Rebuild(from_json(body)?))
        }
        (&Method::POST, ["debug-sessions", sid, "checkpoint"]) => (sid, SessionRequest::Checkpoint),
        (&Method::POST, ["debug-sessions", sid, "reset"]) => {
            (sid, SessionRequest::Reset(from_json(body)?))
        }
        (&Method::GET, ["debug-sessions", sid, "diff"]) => (sid, SessionRequest::Diff),
        (&Method::POST, ["debug-sessions", sid, "promote"]) => {
            (sid, SessionRequest::Promote(from_json(body)?))
        }
        _ => {
            return Err(ApiError::not_found(
                "not_found",
                format!("Unknown CI debug endpoint {method} {}", tail.join("/")),
            ));
        }
    };
    let promotes = matches!(request, SessionRequest::Promote(_));
    let answer = sessions::call(state, caller, path, job_id, sid, request).await?;
    if method == Method::DELETE {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let status = if promotes {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(answer)).into_response())
}

// =============================================================================
// Treat Browser RPCs
// =============================================================================

/// Returns debug snapshot availability, failed derivations, and active `shld_` tokens for a job.
#[treat::rpc(browser)]
pub async fn job_debug_info(
    state: &AppState,
    visitor: Extract<Visitor>,
    path: String,
    job_id: i64,
) -> ApiResult<JobDebugInfo> {
    let Some(viewer) = visitor.user() else {
        return Ok(JobDebugInfo { details: None });
    };
    let project_path = access::project_path(state, &viewer.id, &path).await?;
    debug_info(state, viewer, &project_path, job_id).await
}

pub(crate) async fn debug_info(
    state: &AppState,
    viewer: &user::Model,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<JobDebugInfo> {
    let caller = DebugCaller::User(viewer.clone(), None);
    let (project, job) = match authorize_path(state, &caller, project_path, job_id).await {
        Ok(authorized) => authorized,
        Err(refusal) if !refusal.status.is_server_error() => {
            return Ok(JobDebugInfo { details: None });
        }
        Err(error) => return Err(error),
    };
    let snapshot = load_snapshot(state, &project.id, &job).await?;
    let (_, graph) = job_output(&state.db, &job).await?;
    Ok(JobDebugInfo {
        details: Some(JobDebugDetails {
            vm_unavailable: vm_refusal(state, &job).map(|refusal| refusal.message),
            job_id: job.id,
            effect_dry_run: job.kind == "effect",
            kind: job.kind,
            status: job.status,
            commit_id: job.commit_id,
            build_dirs: build_dirs(snapshot.as_ref()),
            failed_drvs: failed_drvs(graph.as_ref(), snapshot.as_ref()),
            snapshot_available: snapshot.is_some(),
            snapshot_expires_at: snapshot.and_then(|row| time(row.expires_at)),
            active_tokens: list_active_tokens_for_job(&state.db, &project.id, job.id).await?,
            server_origin: state.auth_runtime.origin.trim_end_matches('/').to_owned(),
        }),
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
    let caller = DebugCaller::User(viewer.user().clone(), None);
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
    let caller = DebugCaller::User(viewer.user().clone(), None);
    revoke_debug_token(state, &caller, &project_path, job_id, &token_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixture::ProjectFixture;

    fn hub(edit: impl FnOnce(&mut DebugOptions)) -> DebugHub {
        let mut options = DebugOptions::default();
        edit(&mut options);
        DebugHub::new(options)
    }

    #[test]
    fn starts_at_once_do_not_exceed_the_quota() {
        let hub = hub(|options| {
            options.ci_debug_sessions = 3;
            options.ci_debug_sessions_per_user = 2;
        });
        let users = [UserId::new(), UserId::new()];
        // Those who have a place keep it until all have asked.
        let everyone = std::sync::Barrier::new(16);
        let taken: Vec<Result<usize, NoSlot>> = std::thread::scope(|scope| {
            let starts: Vec<_> = (0..16)
                .map(|index| {
                    let (hub, users, everyone) = (&hub, &users, &everyone);
                    scope.spawn(move || {
                        everyone.wait();
                        let slot = hub.reserve(&users[index % 2]);
                        everyone.wait();
                        slot.map(|_| index % 2)
                    })
                })
                .collect();
            starts
                .into_iter()
                .map(|start| start.join().unwrap())
                .collect()
        });
        let of = |user| taken.iter().filter(|slot| **slot == Ok(user)).count();
        assert_eq!(of(0) + of(1), 3);
        assert!(of(0) <= 2 && of(1) <= 2);

        // All are free again.
        let first = hub.reserve(&users[0]).unwrap();
        let _second = hub.reserve(&users[0]).unwrap();
        assert!(matches!(hub.reserve(&users[0]), Err(NoSlot::User)));
        drop(first);
        let _again = hub.reserve(&users[0]).unwrap();
        let _other = hub.reserve(&users[1]).unwrap();
        assert!(matches!(hub.reserve(&users[1]), Err(NoSlot::Server)));
    }

    #[tokio::test]
    async fn purging_keeps_what_is_used_and_fits_the_rest_into_the_budget() {
        let mut f = ProjectFixture::new("alice/demo").await;
        f.state.debug_hub = hub(|options| options.ci_debug_snapshot_mib = 5);
        let state = &f.state;
        let project = crate::server::proposals::rows::project_id(&*f.project().await);
        let root = ProjectFiles::DebugSnapshots.dir(&state.data_dir, &project);
        let now = now_millis();
        let add = async |job: i64, mib: i64, last_used: i64, expires: i64| {
            let row = "INSERT INTO sandbox_jobs (id, project_id, kind, job_key, commit_id)
                 VALUES (?1, ?2, 'eval', ?1, 'c')";
            let values = [job.into(), project.as_str().into()];
            state.db.execute_raw(statement(row, values)).await.unwrap();
            std::fs::create_dir_all(root.join(job.to_string())).unwrap();
            let dir = root.join(job.to_string()).to_string_lossy().into_owned();
            let insert = "INSERT INTO ci_debug_snapshots
                     (job_id, project_id, commit_id, system, snapshot_dir, size_bytes, created_at, last_used_at, expires_at)
                 VALUES (?, ?, 'c', 'x86_64-linux', ?, ?, 0, ?, ?)";
            let values: [sea_orm::Value; 6] = [
                job.into(),
                project.as_str().into(),
                dir.into(),
                (mib << 20).into(),
                last_used.into(),
                expires.into(),
            ];
            state
                .db
                .execute_raw(statement(insert, values))
                .await
                .unwrap();
        };
        let kept = || {
            let mut kept: Vec<i64> =
                snapshot_dirs(&ProjectFiles::DebugSnapshots.root(&state.data_dir))
                    .unwrap()
                    .into_iter()
                    .map(|(job, _)| job)
                    .collect();
            kept.sort();
            kept
        };
        let later = now + 60_000;
        add(1, 1, 90, now).await; // expired
        add(2, 1, 91, now).await; // expired, and used
        add(3, 2, 10, later).await; // the oldest, and used
        add(4, 2, 20, later).await;
        add(5, 2, 30, later).await;
        std::fs::create_dir_all(root.join("6")).unwrap(); // not recorded
        std::fs::create_dir_all(root.join("7")).unwrap(); // not recorded yet
        let used = [2, 3].map(|job| state.debug_hub.read_snapshot(job).unwrap());
        let captured = state.debug_hub.write_snapshot(7).unwrap();
        // 1, and 4 as the least recently used that may go, and 6.
        assert_eq!(purge_snapshots(state, now).await.unwrap(), 3);
        assert_eq!(kept(), [2, 3, 5, 7]);
        // Nobody can use a snapshot while it is written, or change it while it is used.
        assert!(state.debug_hub.read_snapshot(7).is_none());
        assert!(state.debug_hub.write_snapshot(3).is_none());
        drop((used, captured));
        assert_eq!(purge_snapshots(state, now).await.unwrap(), 2);
        assert_eq!(kept(), [3, 5]);
        // The job of 5 is gone, for example with its proposal.
        let delete = statement("DELETE FROM sandbox_jobs WHERE id = 5", []);
        state.db.execute_raw(delete).await.unwrap();
        assert_eq!(purge_snapshots(state, now).await.unwrap(), 1);
        assert_eq!(kept(), [3]);
    }
}
