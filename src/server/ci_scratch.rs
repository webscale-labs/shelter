//! Ephemeral scratch CI & dry-run effect runs without throwaway commits
//! (`agent-docs/nix-forge-plan.md` §7).
//!
//! Scratch runs are user-owned, hidden (not advertised in `git-upload-pack`, excluded from
//! `shelter_clones` and permanent `prune.rs` pins), capped per user/project, and automatically
//! expire after 7 days or when a newer scratch run for the same `(user_id, change_id)` replaces
//! them.
//!
//! Scratch effects use dry-run secrets (Decision #7):
//! - HTTP secrets with a configured `dry_run_value` substitute that dry-run value.
//! - HTTP secrets without a `dry_run_value` are denied or routed to [`RecordingSinkServer`], which
//!   answers `200 OK` and records every outbound request without touching real external APIs.
//! - SSH connections are disabled by default unless the project opts into `dry_run_ssh_enabled`
//!   with dedicated `dry_run_ssh_principals`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::proposals::service::{
    self as proposal_service, AnonymousSource, CreateProposal, ProposalSource,
};
use crate::server::query::statement;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::server_commit::{self, NewCommit};
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};

/// Scratch runs expire automatically after 7 days.
pub const SCRATCH_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Maximum active scratch runs retained per `(project_id, user_id)`.
pub const MAX_SCRATCH_RUNS_PER_USER_PROJECT: i64 = 20;
/// Maximum cumulative uploaded bytes across active scratch runs per `(project_id, user_id)` (64 MiB).
pub const MAX_SCRATCH_BYTES_PER_USER_PROJECT: i64 = 64 << 20;
/// Maximum request body inspected by [`RecordingSinkServer`].
const MAX_SINK_BODY_BYTES: usize = 1 << 20;

/// One HTTP request recorded by [`RecordingSinkServer`] during a dry-run scratch effect.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedSinkRequest {
    pub method: String,
    pub path: String,
    pub host: String,
    pub content_length: i64,
    pub timestamp: DateTime<Utc>,
}

/// Request payload to start a scratch run on an uploaded commit.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CreateScratchRunRequest {
    pub commit_id: String,
    pub change_id: String,
    #[serde(default)]
    pub run_effects: bool,
    #[serde(default)]
    pub pack_bytes: i64,
}

/// Request payload to edit a file on top of a scratch run and re-run it.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct EditScratchFileRequest {
    pub file_path: String,
    pub content: String,
    pub run_effects: Option<bool>,
}

/// View of a scratch run returned to browsers, REST clients, and `shl ci run`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchRunView {
    pub id: i64,
    pub job_id: Option<i64>,
    pub project_path: String,
    pub change_id: String,
    pub commit_id: String,
    pub ref_name: String,
    pub run_effects: bool,
    pub status: String,
    pub log: Option<String>,
    pub recorded_requests: Vec<RecordedSinkRequest>,
    pub url: String,
    pub jj_bring_back_command: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Full workbench payload for `/[owner]/[project]/scratch/[id]`.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchRunWorkbench {
    pub run: ScratchRunView,
    pub is_owner: bool,
    /// Editable file paths discovered in the scratch commit (prioritizing `flake.nix` and root files).
    pub files: Vec<String>,
    /// Other active scratch runs for the same `(user_id, change_id)`, newest first.
    pub history: Vec<ScratchRunView>,
}

/// Creates the `shelter_scratch_runs` table if it does not exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_scratch_runs (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
             change_id TEXT NOT NULL,
             commit_id TEXT NOT NULL,
             ref_name TEXT NOT NULL,
             run_effects INTEGER NOT NULL DEFAULT 0,
             job_id INTEGER,
             recorded_requests_json TEXT,
             pack_bytes INTEGER NOT NULL DEFAULT 0,
             created_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scratch_user_proj
         ON shelter_scratch_runs (project_id, user_id, change_id, id)",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_scratch_expires
         ON shelter_scratch_runs (expires_at)",
        [],
    ))
    .await?;
    Ok(())
}

/// Deletes expired scratch run rows (older than 7 days).
pub async fn purge_expired(db: &DatabaseConnection, now_ms: i64) -> Result<u64, DbErr> {
    let res = db
        .execute_raw(statement(
            "DELETE FROM shelter_scratch_runs WHERE expires_at <= ?",
            [now_ms.into()],
        ))
        .await?;
    Ok(res.rows_affected())
}

/// Spawns a periodic hourly cleanup task expiring scratch runs older than 7 days.
pub fn spawn_expiry_janitor(db: DatabaseConnection) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(3600));
        interval.tick().await;
        loop {
            interval.tick().await;
            if let Err(err) = purge_expired(&db, now_millis()).await {
                tracing::warn!(%err, "failed to purge expired scratch runs");
            }
        }
    });
}

fn bring_back_command(commit_id: &str, edited_file: Option<&str>) -> String {
    let short = &commit_id[..commit_id.len().min(12)];
    match edited_file {
        Some(path) => format!("shl fetch && jj restore --from {short} -- {path}"),
        None => format!("shl fetch && jj restore --from {short}"),
    }
}

fn valid_hex_id(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Creates a hidden scratch run for `(caller, project_path, commit_id, change_id)`, superseding
/// any earlier queued scratch job for the same `(user_id, change_id)` and enforcing per-user/project
/// count & byte caps.
pub(crate) async fn create_scratch_run(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    req: CreateScratchRunRequest,
) -> ApiResult<ScratchRunView> {
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let commit_id = req.commit_id.trim().to_ascii_lowercase();
    let change_id = req.change_id.trim().to_ascii_lowercase();
    if !valid_hex_id(&commit_id) || !valid_hex_id(&change_id) {
        return Err(ApiError::bad_request(
            "bad_commit_or_change",
            "commit_id and change_id must be valid hex identifiers",
        ));
    }
    let pack_bytes = req.pack_bytes.max(0);
    let now = now_millis();
    let _ = purge_expired(&state.db, now).await;

    // Enforce per-user/project caps (excluding rows for this change_id which we are replacing).
    #[derive(FromQueryResult)]
    struct Usage {
        cnt: i64,
        bytes: i64,
    }
    let usage = Usage::find_by_statement(statement(
        "SELECT COUNT(*) AS cnt, COALESCE(SUM(pack_bytes), 0) AS bytes
         FROM shelter_scratch_runs
         WHERE project_id = ? AND user_id = ? AND change_id <> ? AND expires_at > ?",
        [
            project_row.id.as_str().into(),
            caller.id.as_str().into(),
            change_id.as_str().into(),
            now.into(),
        ],
    ))
    .one(&state.db)
    .await?
    .unwrap_or(Usage { cnt: 0, bytes: 0 });

    if usage.cnt >= MAX_SCRATCH_RUNS_PER_USER_PROJECT {
        return Err(ApiError::conflict(
            "scratch_quota_exceeded",
            format!(
                "At most {MAX_SCRATCH_RUNS_PER_USER_PROJECT} active scratch runs per user and project"
            ),
        ));
    }
    if usage.bytes.saturating_add(pack_bytes) > MAX_SCRATCH_BYTES_PER_USER_PROJECT {
        return Err(ApiError::conflict(
            "scratch_bytes_exceeded",
            "Scratch run storage cap exceeded for this project (64 MiB limit)",
        ));
    }

    // Supersede any earlier queued scratch job for this `(project_id, user_id, change_id)`.
    let prev_job_ids: Vec<i64> = state
        .db
        .query_all_raw(statement(
            "SELECT job_id FROM shelter_scratch_runs
             WHERE project_id = ? AND user_id = ? AND change_id = ? AND job_id IS NOT NULL",
            [
                project_row.id.as_str().into(),
                caller.id.as_str().into(),
                change_id.as_str().into(),
            ],
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get_by_index::<i64>(0).ok())
        .collect();
    for old_job_id in prev_job_ids {
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE sandbox_jobs SET status = 'superseded'
                 WHERE id = ? AND kind = 'scratch' AND status = 'queued'",
                [old_job_id.into()],
            ))
            .await;
    }

    let expires_at = now.saturating_add(SCRATCH_TTL_MS);
    let job_key = format!("scratch:{}:{change_id}:{now}", caller.id.as_str());
    state
        .db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name)
             VALUES (?, 'scratch', ?, ?, 'x86_64-linux', ?, ?)",
            [
                project_row.id.as_str().into(),
                job_key.as_str().into(),
                commit_id.as_str().into(),
                change_id.as_str().into(),
                (req.run_effects.then_some("dry-run-effects")).into(),
            ],
        ))
        .await?;
    let job_id: i64 = state
        .db
        .query_one_raw(statement(
            "SELECT id FROM sandbox_jobs WHERE project_id = ? AND kind = 'scratch' AND job_key = ?",
            [project_row.id.as_str().into(), job_key.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok())
        .unwrap_or(0);

    let ref_name = format!("scratch-{job_id}");
    state
        .db
        .execute_raw(statement(
            "INSERT INTO shelter_scratch_runs
                 (project_id, user_id, change_id, commit_id, ref_name, run_effects, job_id, pack_bytes, created_at, expires_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            [
                project_row.id.as_str().into(),
                caller.id.as_str().into(),
                change_id.as_str().into(),
                commit_id.as_str().into(),
                ref_name.as_str().into(),
                i64::from(req.run_effects).into(),
                job_id.into(),
                pack_bytes.into(),
                now.into(),
                expires_at.into(),
            ],
        ))
        .await?;
    let scratch_id: i64 = state
        .db
        .query_one_raw(statement(
            "SELECT id FROM shelter_scratch_runs WHERE job_id = ? ORDER BY id DESC LIMIT 1",
            [job_id.into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok())
        .unwrap_or(0);

    state.runner_hub.notify_jobs();
    get_scratch_run_inner(
        state,
        &caller.id,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await
}

pub(crate) async fn get_scratch_run_inner(
    state: &AppState,
    user_id: &UserId,
    project_id: &ProjectId,
    project_path: &str,
    scratch_id: i64,
) -> ApiResult<ScratchRunView> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        job_id: Option<i64>,
        change_id: String,
        commit_id: String,
        ref_name: String,
        run_effects: i64,
        recorded_requests_json: Option<String>,
        created_at: i64,
        expires_at: i64,
        status: Option<String>,
        log: Option<String>,
    }
    let row = Row::find_by_statement(statement(
        "SELECT s.id, s.job_id, s.change_id, s.commit_id, s.ref_name, s.run_effects,
                s.recorded_requests_json, s.created_at, s.expires_at,
                j.status, j.log
         FROM shelter_scratch_runs s
         LEFT JOIN sandbox_jobs j ON j.id = s.job_id
         WHERE s.id = ? AND s.project_id = ? AND s.user_id = ?",
        [
            scratch_id.into(),
            project_id.as_str().into(),
            user_id.as_str().into(),
        ],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("scratch_not_found", "Scratch run not found"))?;

    let origin = state.auth_runtime.origin.trim_end_matches('/');
    let recorded_requests: Vec<RecordedSinkRequest> = row
        .recorded_requests_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let created_at = DateTime::from_timestamp_millis(row.created_at).unwrap_or_else(Utc::now);
    let expires_at = DateTime::from_timestamp_millis(row.expires_at).unwrap_or_else(Utc::now);
    let url = format!("{origin}/{project_path}/scratch/{}", row.id);
    let jj_bring_back_command = bring_back_command(&row.commit_id, None);
    Ok(ScratchRunView {
        id: row.id,
        job_id: row.job_id,
        project_path: project_path.to_owned(),
        change_id: row.change_id,
        commit_id: row.commit_id,
        ref_name: row.ref_name,
        run_effects: row.run_effects != 0,
        status: row.status.unwrap_or_else(|| "queued".to_owned()),
        log: row.log,
        recorded_requests,
        url,
        jj_bring_back_command,
        created_at,
        expires_at,
    })
}

pub(crate) async fn list_scratch_runs_inner(
    state: &AppState,
    user_id: &UserId,
    project_id: &ProjectId,
    project_path: &str,
    limit: u64,
) -> ApiResult<Vec<ScratchRunView>> {
    let now = now_millis();
    let lim = i64::try_from(limit.clamp(1, 50)).unwrap_or(20);
    let ids: Vec<i64> = state
        .db
        .query_all_raw(statement(
            "SELECT id FROM shelter_scratch_runs
             WHERE project_id = ? AND user_id = ? AND expires_at > ?
             ORDER BY id DESC LIMIT ?",
            [
                project_id.as_str().into(),
                user_id.as_str().into(),
                now.into(),
                lim.into(),
            ],
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get_by_index::<i64>(0).ok())
        .collect();
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        if let Ok(view) = get_scratch_run_inner(state, user_id, project_id, project_path, id).await
        {
            out.push(view);
        }
    }
    Ok(out)
}

/// Edits one file on top of an existing scratch run, creating a new hidden server-signed commit
/// and queueing a fresh scratch run for it.
pub(crate) async fn edit_and_rerun_inner(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    scratch_id: i64,
    req: EditScratchFileRequest,
) -> ApiResult<ScratchRunView> {
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let prev = get_scratch_run_inner(
        state,
        &caller.id,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let parent_id = CommitId::try_from_hex(&prev.commit_id)
        .ok_or_else(|| ApiError::bad_request("bad_commit", "Scratch parent commit is malformed"))?;
    let repo_path = RepoPathBuf::from_relative_path(req.file_path.trim()).map_err(|err| {
        ApiError::bad_request("bad_file_path", format!("Invalid file path: {err}"))
    })?;
    if repo_path.is_root() {
        return Err(ApiError::bad_request(
            "bad_file_path",
            "File path cannot be empty",
        ));
    }

    let snapshot = state.registry.snapshot(project_path).await?;
    let written = server_commit::write(
        state,
        &snapshot,
        caller,
        NewCommit {
            parent: parent_id,
            files: vec![(repo_path.clone(), Bytes::from(req.content.into_bytes()))],
            description: format!("scratch edit: {}", req.file_path.trim()),
            change_id: None,
        },
    )
    .await?;

    let new_commit_hex = hex::encode(written.id.as_bytes());
    let mut view = create_scratch_run(
        state,
        caller,
        project_path,
        CreateScratchRunRequest {
            commit_id: new_commit_hex.clone(),
            change_id: prev.change_id,
            run_effects: req.run_effects.unwrap_or(prev.run_effects),
            pack_bytes: 0,
        },
    )
    .await?;
    view.jj_bring_back_command = bring_back_command(&new_commit_hex, Some(req.file_path.trim()));
    Ok(view)
}

/// Lists the caller's active scratch runs for a project.
#[treat::rpc(browser)]
pub async fn project_scratch_runs(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<u64>,
) -> ApiResult<Vec<ScratchRunView>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    list_scratch_runs_inner(
        state,
        &viewer.user().id,
        &project_row.id,
        &project_row.path,
        limit.unwrap_or(20),
    )
    .await
}

/// Starts a scratch run from an existing commit in the project (browser RPC).
#[treat::rpc(browser)]
pub async fn start_scratch_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit_id: String,
    change_id: String,
    run_effects: bool,
) -> ApiResult<ScratchRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    create_scratch_run(
        state,
        viewer.user(),
        &project_path,
        CreateScratchRunRequest {
            commit_id,
            change_id,
            run_effects,
            pack_bytes: 0,
        },
    )
    .await
}

/// Edits a file (e.g. `flake.nix`) on a scratch run and queues a new scratch run on top.
#[treat::rpc(browser)]
pub async fn edit_and_rerun_scratch(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    input: EditScratchFileRequest,
) -> ApiResult<ScratchRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    edit_and_rerun_inner(state, viewer.user(), &project_path, scratch_id, input).await
}

/// Maximum number of editable paths listed in the scratch workbench file picker.
const MAX_WORKBENCH_FILES: usize = 128;
/// Maximum file size loaded into the browser scratch editor (512 KiB).
const MAX_WORKBENCH_FILE_BYTES: u64 = 512 << 10;

async fn load_scratch_row_for_viewer(
    state: &AppState,
    viewer: &user::Model,
    project_id: &ProjectId,
    project_path: &str,
    scratch_id: i64,
) -> ApiResult<(ScratchRunView, UserId, bool)> {
    #[derive(FromQueryResult)]
    struct OwnerRow {
        user_id: UserId,
    }
    let owner = OwnerRow::find_by_statement(statement(
        "SELECT user_id FROM shelter_scratch_runs WHERE id = ? AND project_id = ?",
        [scratch_id.into(), project_id.as_str().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("scratch_not_found", "Scratch run not found"))?;

    let is_owner = owner.user_id.as_str() == viewer.id.as_str();
    if !is_owner && !can_maintain(&state.db, project_id, viewer).await? {
        return Err(ApiError::not_found(
            "scratch_not_found",
            "Scratch run not found",
        ));
    }
    let owner_id = owner.user_id;
    let run = get_scratch_run_inner(state, &owner_id, project_id, project_path, scratch_id).await?;
    Ok((run, owner_id, is_owner))
}

async fn list_commit_editable_files(
    state: &AppState,
    project_path: &ProjectPath,
    commit_hex: &str,
) -> Vec<String> {
    let Some(commit_id) = CommitId::try_from_hex(commit_hex) else {
        return Vec::new();
    };
    let Ok(snapshot) = state.registry.snapshot(project_path).await else {
        return Vec::new();
    };
    snapshot
        .with_repo(move |repo| {
            let store = repo.store();
            let Ok(commit) = store.get_commit(&commit_id) else {
                return Vec::new();
            };
            let backend = ShelterBackend::of(store);
            let mut paths = Vec::new();
            for (repo_path, value) in commit.tree().entries() {
                if paths.len() >= MAX_WORKBENCH_FILES {
                    break;
                }
                let Ok(value) = value else { continue };
                let Some(Some(TreeValue::File { id: file_id, .. })) = value.as_resolved() else {
                    continue;
                };
                let size = pollster::block_on(backend.file_size(file_id)).unwrap_or(u64::MAX);
                if size > MAX_WORKBENCH_FILE_BYTES {
                    continue;
                }
                paths.push(repo_path.as_internal_file_string().to_owned());
            }
            // Keep flake.nix / nix files near the top for instant access.
            paths.sort_by(|a, b| {
                let rank = |p: &str| match p {
                    "flake.nix" => 0,
                    "flake.lock" => 1,
                    p if p.ends_with(".nix") => 2,
                    p if !p.contains('/') => 3,
                    _ => 4,
                };
                rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
            });
            paths
        })
        .await
        .unwrap_or_default()
}

/// Loads the Scratch Run Workbench (run details, editable files, and same-change history).
#[treat::rpc(browser)]
pub async fn scratch_run_workbench(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
) -> ApiResult<ScratchRunWorkbench> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let (run, owner_id, is_owner) = load_scratch_row_for_viewer(
        state,
        viewer.user(),
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let files = list_commit_editable_files(state, &project_path, &run.commit_id).await;
    let now = now_millis();
    let history_ids: Vec<i64> = state
        .db
        .query_all_raw(statement(
            "SELECT id FROM shelter_scratch_runs
             WHERE project_id = ? AND user_id = ? AND change_id = ? AND expires_at > ?
             ORDER BY id DESC LIMIT 12",
            [
                project_row.id.as_str().into(),
                owner_id.as_str().into(),
                run.change_id.as_str().into(),
                now.into(),
            ],
        ))
        .await?
        .into_iter()
        .filter_map(|r| r.try_get_by_index::<i64>(0).ok())
        .collect();
    let mut history = Vec::with_capacity(history_ids.len());
    for hid in history_ids {
        if let Ok(item) =
            get_scratch_run_inner(state, &owner_id, &project_row.id, &project_row.path, hid).await
        {
            history.push(item);
        }
    }
    Ok(ScratchRunWorkbench {
        run,
        is_owner,
        files,
        history,
    })
}

/// Reads a single UTF-8 file from a scratch run's commit for the browser editor.
#[treat::rpc(browser)]
pub async fn read_scratch_file(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    file_path: String,
) -> ApiResult<String> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let (run, _, _) = load_scratch_row_for_viewer(
        state,
        viewer.user(),
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let repo_path = RepoPathBuf::from_relative_path(file_path.trim()).map_err(|err| {
        ApiError::bad_request("bad_file_path", format!("Invalid file path: {err}"))
    })?;
    if repo_path.is_root() {
        return Err(ApiError::bad_request(
            "bad_file_path",
            "File path cannot be empty",
        ));
    }
    let commit_id = CommitId::try_from_hex(&run.commit_id)
        .ok_or_else(|| ApiError::bad_request("bad_commit", "Scratch commit is malformed"))?;
    let snapshot = state.registry.snapshot(&project_path).await?;
    snapshot
        .with_repo(move |repo| {
            let store = repo.store();
            let commit = store
                .get_commit(&commit_id)
                .map_err(|e| ApiError::internal(format!("read commit: {e}")))?;
            let value = pollster::block_on(commit.tree().path_value(&repo_path))
                .map_err(|e| ApiError::internal(format!("read tree path: {e}")))?;
            let Some(Some(TreeValue::File { id: file_id, .. })) = value.as_resolved() else {
                return Err(ApiError::not_found(
                    "file_not_found",
                    "File does not exist in this scratch commit",
                ));
            };
            let backend = ShelterBackend::of(store);
            let size = pollster::block_on(backend.file_size(file_id))
                .map_err(|e| ApiError::internal(format!("stat file: {e}")))?;
            if size > MAX_WORKBENCH_FILE_BYTES {
                return Err(ApiError::bad_request(
                    "file_too_large",
                    "File exceeds the 512 KiB browser editor limit",
                ));
            }
            let bytes = pollster::block_on(backend.read_file_bytes(file_id))
                .map_err(|e| ApiError::internal(format!("read file: {e}")))?;
            let Some(text) = files::text(&bytes) else {
                return Err(ApiError::bad_request(
                    "binary_file",
                    "Binary files cannot be edited in the scratch workbench",
                ));
            };
            Ok::<_, ApiError>(text.to_owned())
        })
        .await?
}

/// Promotes a scratch run's commit directly into an open anonymous Proposal on the project.
#[treat::rpc(browser)]
pub async fn promote_scratch_to_proposal(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    scratch_id: i64,
    title: String,
    body: String,
) -> ApiResult<i64> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    let prev = get_scratch_run_inner(
        state,
        &viewer.user().id,
        &project_row.id,
        &project_row.path,
        scratch_id,
    )
    .await?;
    let created = proposal_service::create(
        state,
        viewer.user(),
        &project_path,
        CreateProposal {
            title,
            body,
            to_bookmark: None,
            draft: false,
            cuts: Vec::new(),
            closes: Vec::new(),
            source: ProposalSource::Anonymous(AnonymousSource {
                head_commit_id: prev.commit_id,
                packs: Vec::new(),
            }),
        },
    )
    .await?;
    Ok(created.proposal.number)
}

// ---------------------------------------------------------------------------
// Dry-run Recording 200 Sink (Decision #7)
// ---------------------------------------------------------------------------

/// Host-side Unix-socket HTTP/1.1 sink used during scratch dry-run effects for hosts that have no
/// configured `dry_run_value` or opt into non-destructive request recording. Answers `200 OK`
/// without making any outbound network call.
pub struct RecordingSinkServer {
    socket_path: PathBuf,
    _dir: tempfile::TempDir,
    task: AbortHandle,
    requests: Arc<Mutex<Vec<RecordedSinkRequest>>>,
}

impl Drop for RecordingSinkServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RecordingSinkServer {
    pub fn start() -> anyhow::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix("shelter-dryrun-sink-")
            .tempdir()
            .context("create temp dir for recording sink")?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket_path = dir.path().join("sink.sock");
        let listener = UnixListener::bind(&socket_path).context("bind recording sink socket")?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;

        let requests: Arc<Mutex<Vec<RecordedSinkRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let r = Arc::clone(&reqs_bg);
                tokio::spawn(async move {
                    let _ = handle_sink_conn(stream, r).await;
                });
            }
        })
        .abort_handle();

        Ok(Self {
            socket_path,
            _dir: dir,
            task,
            requests,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn recorded_requests(&self) -> Vec<RecordedSinkRequest> {
        self.requests.lock().clone()
    }
}

async fn handle_sink_conn(
    stream: UnixStream,
    requests: Arc<Mutex<Vec<RecordedSinkRequest>>>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(());
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();

    let mut host = String::new();
    let mut content_length = 0usize;
    loop {
        let mut hdr = String::new();
        let n = reader.read_line(&mut hdr).await?;
        if n == 0 || hdr == "\r\n" || hdr == "\n" {
            break;
        }
        if let Some((k, v)) = hdr.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host = v.trim().to_owned();
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }
    if content_length > 0 && content_length <= MAX_SINK_BODY_BYTES {
        let mut discard = vec![0u8; content_length];
        let _ = reader.read_exact(&mut discard).await;
    }

    requests.lock().push(RecordedSinkRequest {
        method,
        path,
        host,
        content_length: content_length as i64,
        timestamp: Utc::now(),
    });

    let body = b"{\"dry_run_sink\":true}";
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut s = reader.into_inner();
    s.write_all(resp.as_bytes()).await?;
    s.write_all(body).await?;
    s.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn scratch_runs_supersede_same_change_and_expire_after_ttl() {
        let f = ProjectFixture::new("alice/scratch").await;
        let path = f.project_path();

        let r1 = create_scratch_run(
            &f.state,
            &f.alice.user,
            &path,
            CreateScratchRunRequest {
                commit_id: "1111111111111111111111111111111111111111".into(),
                change_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                run_effects: false,
                pack_bytes: 1024,
            },
        )
        .await
        .unwrap();
        assert_eq!(r1.status, "queued");
        assert!(r1.url.contains("/alice/scratch/scratch/"));

        // Second run on same `(user, change_id)` supersedes first queued job.
        let r2 = create_scratch_run(
            &f.state,
            &f.alice.user,
            &path,
            CreateScratchRunRequest {
                commit_id: "2222222222222222222222222222222222222222".into(),
                change_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                run_effects: true,
                pack_bytes: 2048,
            },
        )
        .await
        .unwrap();
        assert_eq!(r2.status, "queued");

        let proj_row = access::readable(&f.state.db, &f.alice.user.id, path.as_str())
            .await
            .unwrap();
        let r1_after = get_scratch_run_inner(
            &f.state,
            &f.alice.user.id,
            &proj_row.id,
            &proj_row.path,
            r1.id,
        )
        .await
        .unwrap();
        assert_eq!(r1_after.status, "superseded");

        // Purging past TTL cleans up expired scratch rows.
        let deleted = purge_expired(&f.state.db, now_millis() + SCRATCH_TTL_MS + 1000)
            .await
            .unwrap();
        assert_eq!(deleted, 2);
    }

    #[tokio::test]
    async fn recording_sink_answers_200_and_logs_requests() {
        let sink = RecordingSinkServer::start().unwrap();
        let mut client = UnixStream::connect(sink.socket_path()).await.unwrap();
        client
            .write_all(
                b"POST /v1/deploys HTTP/1.1\r\nHost: api.example.com\r\nContent-Length: 4\r\n\r\ntest",
            )
            .await
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert!(text.contains("dry_run_sink"), "{text}");

        let logged = sink.recorded_requests();
        assert_eq!(logged.len(), 1);
        assert_eq!(logged[0].method, "POST");
        assert_eq!(logged[0].path, "/v1/deploys");
        assert_eq!(logged[0].host, "api.example.com");
        assert_eq!(logged[0].content_length, 4);
    }
}
