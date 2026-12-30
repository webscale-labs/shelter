//! The live debug VMs of failed CI jobs: one per session, with the commands, files and terminals that
//! its user asks for.
//!
//! A session takes its place in the quota before its VM starts, and gives it back when the VM is
//! gone. To end one, [`Session::closing`] is set: whatever uses the VM then lets go of it, however
//! long it would have taken.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{FutureExt as _, SinkExt as _, StreamExt as _};
use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Mutex;
use playpen_nix::{
    DebugDirListing, DebugExecRequest, DebugExecResult, DebugFileType, DebugMode, DebugStreamChunk,
    DebugVm, DebugWorkspaceDiff, MAX_DEBUG_FILE_BYTES, Utf8Stream,
};
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{RwLock, RwLockReadGuard, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnboundedReceiverStream;
use treat::axum::Json;
use treat::axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use treat::axum::http::{HeaderValue, StatusCode, header};
use treat::axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::api::{QueryPairs, param};
use crate::server::ci::{self, CacheAccess, CheckStatus, Runner, guest};
use crate::server::ci_debug::{
    DebugCaller, DebugHub, DebugSessionSummary, ExecRequestBody, JobRow, NoSlot, PromoteBody,
    RebuildBody, ResetBody, SessionRequest, Slot, SnapshotGuard, StartKey, access_ends,
    authorize_path, delete_snapshot, failed_drvs, failed_nodes, load_snapshot, purge_snapshots,
    recheck, time, to_json, vm_refusal,
};
use crate::server::ci_effects;
use crate::server::ci_graph::BuildGraph;
use crate::server::ci_options::DebugOptions;
use crate::server::ci_scratch::{self, CreateScratchRunRequest};
use crate::server::ci_shelter_pins::ExportedShelterTree;
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::query::{scalar, statement};
use crate::server::server_commit::{self, Entry, NewCommit};
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

const DEFAULT_EXEC_TIMEOUT_SECS: u64 = 60;
const DEFAULT_REBUILD_TIMEOUT_SECS: u64 = 300;
const MAX_EXEC_TIMEOUT_SECS: u64 = 600;
/// What one command may print to each of its two outputs.
const MAX_EXEC_OUTPUT_BYTES: usize = 512 << 10;
/// What a promotion may change: the server reads all of it before it writes the commit.
const MAX_PROMOTE_FILES: usize = 2_000;
const MAX_PROMOTE_BYTES: u64 = 32 << 20;
/// What one session does at once, terminals aside: each answer is in the server's memory.
const MAX_REQUESTS: usize = 8;
const MAX_TERMINAL_MESSAGE_BYTES: usize = 1 << 20;
/// How long a checkpoint or a rewind waits for the commands that use the VM.
const EXCLUSIVE_WAIT: Duration = Duration::from_secs(5);
/// For a session whose snapshot can't be restored.
const SNAPSHOT_LOST: &str = "The saved state of the failed build can't be used, for example because \
     the server was updated. This VM starts from the commit.";
/// How long the janitor waits to learn whether a session's user still has access.
const REAP_CHECK_LIMIT: Duration = Duration::from_secs(20);

pub(crate) struct Session {
    id: String,
    project_id: ProjectId,
    job_id: i64,
    commit_id: String,
    owner: user::Model,
    mode: &'static str,
    /// The effect that failed, if the job ran one.
    effect: Option<String>,
    failed_drvs: Vec<String>,
    notice: Option<&'static str>,
    preparation_log: String,
    created_at: i64,
    last_used: AtomicI64,
    /// The requests under way. A session with one is not idle.
    busy: AtomicUsize,
    /// Set once, when the session is to end.
    closing: watch::Sender<bool>,
    /// `None` once the VM is gone.
    vm: RwLock<Option<LiveVm>>,
    build_dirs: Mutex<Vec<String>>,
    checkpoints: Mutex<Checkpoints>,
}

#[derive(Clone, Default)]
struct Checkpoints {
    ids: Vec<String>,
    bytes: u64,
}

struct LiveVm {
    // Dropped before what it uses.
    vm: DebugVm,
    held: Held,
}

/// What the VM reads from the host, and its place in the quota.
struct Held {
    _checkout: ci::Checkout,
    _pinned_trees: Vec<ExportedShelterTree>,
    _snapshot: Option<SnapshotGuard>,
    _slot: Slot,
}

struct VmGuard<'a>(RwLockReadGuard<'a, Option<LiveVm>>);

impl Deref for VmGuard<'_> {
    type Target = DebugVm;

    fn deref(&self) -> &DebugVm {
        &self.0.as_ref().expect("checked by Session::vm").vm
    }
}

/// Counts as a request under way until it is dropped.
struct Busy<'a>(&'a Session);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

fn session_closed() -> ApiError {
    ApiError::conflict("session_closed", "The debug session has ended")
}

/// The failure of a request that the VM refused or failed to do.
fn vm_error(code: &'static str, error: playpen_nix::Error) -> ApiError {
    use playpen_nix::Error;
    match error {
        Error::Invalid(_)
        | Error::Refused(_)
        | Error::Guest(_)
        | Error::UnsupportedArch(_)
        | Error::Sandbox(
            playpen::Error::Guest { .. }
            | playpen::Error::InvalidArgument(_)
            | playpen::Error::SnapshotRefused(_),
        ) => ApiError::bad_request(code, error.to_string()),
        error => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "debug_vm_failed",
            format!("The debug VM failed: {error}"),
        ),
    }
}

impl Session {
    fn touch(&self) {
        self.last_used.store(now_millis(), Ordering::Relaxed);
    }

    fn is_closing(&self) -> bool {
        *self.closing.borrow()
    }

    /// Waits until the session is to end.
    async fn ended(&self) {
        // It can't fail: the sender is in `self`.
        let _ = self.closing.subscribe().wait_for(|closing| *closing).await;
    }

    async fn vm(&self) -> ApiResult<VmGuard<'_>> {
        let vm = self.vm.read().await;
        if vm.is_none() {
            return Err(session_closed());
        }
        Ok(VmGuard(vm))
    }

    /// Does `work`, which uses the VM, unless the session ends or `caller` loses their access first.
    /// `work` is dropped then, which kills its command. Refused while [`MAX_REQUESTS`] others are under way.
    async fn run<T>(
        &self,
        state: &AppState,
        caller: &DebugCaller,
        work: impl Future<Output = ApiResult<T>>,
    ) -> ApiResult<T> {
        let others = self.busy.fetch_add(1, Ordering::Relaxed);
        let _busy = Busy(self);
        if others >= MAX_REQUESTS {
            return Err(ApiError::conflict(
                "session_busy",
                format!(
                    "The debug session already does {MAX_REQUESTS} things at once; try again when one has ended"
                ),
            ));
        }
        tokio::select! {
            biased;
            () = self.ended() => Err(session_closed()),
            error = access_ends(state, caller, &self.project_id, self.job_id) => Err(error),
            result = work => result,
        }
    }

    /// [`Session::run`] for `work` that needs the VM alone.
    async fn run_alone<T>(
        &self,
        state: &AppState,
        caller: &DebugCaller,
        work: impl AsyncFnOnce(&mut DebugVm) -> ApiResult<T>,
    ) -> ApiResult<T> {
        self.run(state, caller, async {
            let vm = tokio::time::timeout(EXCLUSIVE_WAIT, self.vm.write()).await;
            let mut vm = vm.map_err(|_| {
                ApiError::conflict(
                    "session_busy",
                    "A command is still running in the debug VM; try again when it has ended",
                )
            })?;
            work(&mut vm.as_mut().ok_or_else(session_closed)?.vm).await
        })
        .await
    }

    async fn exec(
        &self,
        state: &AppState,
        caller: &DebugCaller,
        body: ExecRequestBody,
        on_chunk: impl FnMut(DebugStreamChunk),
    ) -> ApiResult<DebugExecResult> {
        let result = self
            .run(state, caller, async {
                let request = exec_request(body)?;
                let vm = self.vm().await?;
                let run = vm.exec_streaming(request, on_chunk).await;
                run.map_err(|error| vm_error("exec_failed", error))
            })
            .await;
        self.count(&state.db, "exec_count").await;
        result
    }

    /// Ends the session and returns when its VM is gone, with all that it used.
    async fn shut_down(&self) {
        self.closing.send_replace(true);
        // Everyone else lets go now.
        if let Some(LiveVm { vm, held }) = self.vm.write().await.take() {
            vm.close().await;
            drop(held);
        }
    }

    /// Adds one to a counter of the session's audit row.
    async fn count(&self, db: &DatabaseConnection, column: &str) {
        let sql = format!(
            "UPDATE ci_debug_sessions SET {column} = {column} + 1, last_activity_at = ? WHERE session_id = ?"
        );
        self.audit(db, &sql, [now_millis().into(), self.id.as_str().into()])
            .await;
    }

    async fn audit<const N: usize>(
        &self,
        db: &DatabaseConnection,
        sql: &str,
        values: [sea_orm::Value; N],
    ) {
        if let Err(err) = db.execute_raw(statement(sql, values)).await {
            tracing::error!(session_id = %self.id, %err, "a debug session's audit row is incomplete");
        }
    }

    fn summary(&self, options: &DebugOptions, project_path: String) -> DebugSessionSummary {
        let at = |millis: i64, secs: u64| {
            let after = i64::try_from(secs).unwrap_or(i64::MAX).saturating_mul(1000);
            time(millis.saturating_add(after)).unwrap_or(DateTime::<Utc>::MAX_UTC)
        };
        let expires_at = at(self.created_at, options.ci_debug_session_secs);
        let last_used = self.last_used.load(Ordering::Relaxed);
        DebugSessionSummary {
            session_id: self.id.clone(),
            job_id: self.job_id,
            project_path,
            mode: self.mode.to_owned(),
            status: if self.is_closing() {
                "closing"
            } else {
                "active"
            }
            .to_owned(),
            failed_drvs: self.failed_drvs.clone(),
            build_dirs: self.build_dirs.lock().clone(),
            checkpoints: self.checkpoints.lock().ids.clone(),
            workspace: "/workspace".to_owned(),
            effect_dry_run: self.effect.is_some(),
            effect_command: self.effect.as_ref().map_or_else(Vec::new, |name| {
                let environment = format!(
                    "{}/{}",
                    shelter_effects::FILES,
                    shelter_effects::ENVIRONMENT
                );
                vec![
                    playpen_nix::DEBUG_EFFECT.to_owned(),
                    name.clone(),
                    environment,
                ]
            }),
            notice: self.notice.map(str::to_owned),
            preparation_log: self.preparation_log.clone(),
            created_at: at(self.created_at, 0),
            idle_expires_at: at(last_used, options.ci_debug_idle_secs).min(expires_at),
            expires_at,
        }
    }
}

impl DebugHub {
    fn session(&self, id: &str) -> Option<Arc<Session>> {
        self.inner.state.lock().sessions.get(id).cloned()
    }

    fn sessions(&self) -> Vec<Arc<Session>> {
        let mut sessions: Vec<_> = self.inner.state.lock().sessions.values().cloned().collect();
        sessions.sort_by_key(|session| session.created_at);
        sessions
    }

    /// What the checkpoints of the live sessions take on disk.
    pub(super) fn checkpoint_bytes(&self) -> u64 {
        let sessions = self.sessions();
        sessions
            .iter()
            .map(|session| session.checkpoints.lock().bytes)
            .sum()
    }
}

/// Opens a live airgapped debug VM for `(project_path, job_id)`, restoring its failure snapshot
/// when available or falling back to a cold offline boot. If `caller` is starting one for the job
/// already, gives that one.
pub(crate) async fn open(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<DebugSessionSummary> {
    let (project, job) = authorize_path(state, caller, project_path, job_id).await?;
    if let Some(refusal) = vm_refusal(state, &job) {
        return Err(refusal);
    }
    let runner = state.ci.clone().expect("checked by vm_refusal");
    let options = state.debug_hub.options();
    let key = StartKey {
        user: caller.user().id.clone(),
        token: caller.token_id().map(str::to_owned),
        job_id,
    };
    let started = {
        let mut starting = state.debug_hub.inner.starting.lock();
        match starting.get(&key) {
            Some(started) => Ok(started.clone()),
            None => state.debug_hub.reserve(&key.user).map(|slot| {
                // In a task of its own: a caller who doesn't wait for a slow start finds the session
                // later, and its place is never free while its VM runs.
                let (state, caller) = (state.clone(), caller.clone());
                let done = StartDone(state.debug_hub.clone(), key.clone());
                let task = tokio::spawn(async move {
                    // Dropped once the session is listed, or failed to start.
                    let _done = done;
                    let session = start(&state, &caller, &project, job, &runner, slot).await?;
                    Ok(session.summary(state.debug_hub.options(), project.path))
                });
                let started = async { task.await.map_err(ApiError::internal)? };
                let started = started.boxed().shared();
                starting.insert(key, started.clone());
                started
            }),
        }
    };
    match started {
        Ok(started) => started.await,
        Err(NoSlot::Server) => {
            let limit = options.ci_debug_sessions;
            Err(ApiError::conflict(
                "debug_quota_global",
                format!("All {limit} debug VMs of this server are in use; try again later"),
            ))
        }
        Err(NoSlot::User) => {
            let limit = options.ci_debug_sessions_per_user;
            let live = live_sessions(state, caller).await?;
            Err(ApiError::conflict(
                "debug_quota_user",
                format!("You already have {limit} debug VMs; go on with one, or stop it first"),
            )
            .with_details(json!({ "sessions": live })))
        }
    }
}

/// Takes a start off the hub's `starting` when it is dropped.
struct StartDone(DebugHub, StartKey);

impl Drop for StartDone {
    fn drop(&mut self) {
        self.0.inner.starting.lock().remove(&self.1);
    }
}

async fn start(
    state: &AppState,
    caller: &DebugCaller,
    project: &project::Model,
    job: JobRow,
    runner: &Runner,
    slot: Slot,
) -> ApiResult<Arc<Session>> {
    let failure = |error: anyhow::Error| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "debug_boot_failed",
            format!("Could not start the debug VM: {error:#}"),
        )
    };
    let checkout = ci::export_source(state, &project.id, &job.commit_id)
        .await
        .map_err(failure)?;
    // Taken before the row is read, so that nobody deletes the files behind it.
    let mut guard = state.debug_hub.read_snapshot(job.id);
    let snapshot = match &guard {
        Some(_) => load_snapshot(state, &project.id, &job).await?,
        None => None,
    };
    let failed_drvs = failed_drvs(job.graph().as_ref(), snapshot.as_ref());

    let effect = if job.kind == "effect" {
        let user = &caller.user().id;
        Some(
            ci_effects::debug_effect(state, job.id, user)
                .await
                .map_err(failure)?,
        )
    } else {
        None
    };

    let (mut restored, mut notice, mut refused) = (None, None, false);
    if let Some(row) = &snapshot {
        let dir = Path::new(&row.snapshot_dir);
        match guest::open_debug_vm_from_snapshot(runner, dir, &checkout.source()).await {
            Ok(vm) => restored = Some(vm),
            Err(error) => {
                tracing::warn!(job_id = job.id, %error, "failed to restore debug snapshot; falling back to cold boot");
                notice = Some(SNAPSHOT_LOST);
                refused = guest::is_snapshot_refused(&error);
            }
        }
    }
    let (vm, pinned_trees) = match restored {
        Some(vm) => (vm, Vec::new()),
        None => {
            guard = None;
            if refused && let Err(err) = delete_snapshot(state, job.id).await {
                tracing::warn!(job_id = job.id, %err, "could not delete an unusable debug snapshot");
            }
            let mut wanted: Vec<&str> = failed_drvs.iter().map(String::as_str).collect();
            async {
                let guest = guest::start(
                    state,
                    runner,
                    &checkout,
                    Some(job.id),
                    job.bookmark.as_deref(),
                    CacheAccess::Read,
                )
                .await?;
                let Some(effect) = &effect else {
                    return guest.into_debug_vm(&checkout.source(), &wanted).await;
                };
                wanted.extend(effect.derivation.as_deref());
                let (vm, trees) = guest.into_debug_vm(&checkout.source(), &wanted).await?;
                if let Err(error) = vm.add_files(shelter_effects::FILES, &effect.files).await {
                    vm.close().await;
                    return Err(error.into());
                }
                Ok((vm, trees))
            }
            .await
            .map_err(failure)?
        }
    };

    let now = now_millis();
    let build_dirs = vm.discover_build_dirs().await;
    let mut id = [0u8; 8];
    let id = getrandom::fill(&mut id).map(|()| format!("dbg_{}", hex::encode(id)));
    let mode = match vm.mode() {
        DebugMode::Snapshot => "snapshot",
        DebugMode::ColdBoot => "cold_boot",
    };
    let recorded = async {
        let id = id.map_err(ApiError::internal)?;
        let insert = "INSERT INTO ci_debug_sessions
                 (session_id, project_id, job_id, user_id, token_id, mode, status, created_at, last_activity_at)
             VALUES (?, ?, ?, ?, ?, ?, 'active', ?, ?)";
        let values: [sea_orm::Value; 8] = [
            id.as_str().into(),
            project.id.as_str().into(),
            job.id.into(),
            caller.user().id.as_str().into(),
            caller.token_id().into(),
            mode.into(),
            now.into(),
            now.into(),
        ];
        state.db.execute_raw(statement(insert, values)).await?;
        if mode == "snapshot" {
            let used = "UPDATE ci_debug_snapshots SET last_used_at = ? WHERE job_id = ?";
            let values: [sea_orm::Value; 2] = [now.into(), job.id.into()];
            state.db.execute_raw(statement(used, values)).await?;
        }
        ApiResult::Ok(id)
    }
    .await;
    let (id, build_dirs) = match (recorded, build_dirs) {
        (Ok(id), Ok(dirs)) => (id, dirs),
        (recorded, dirs) => {
            vm.close().await;
            recorded?;
            return Err(dirs.map_or_else(|error| failure(error.into()), |_| session_closed()));
        }
    };
    let session = Arc::new(Session {
        id: id.clone(),
        project_id: project.id.clone(),
        job_id: job.id,
        commit_id: job.commit_id,
        owner: caller.user().clone(),
        mode,
        effect: effect.map(|effect| effect.name),
        failed_drvs,
        notice,
        preparation_log: vm.preparation_log().to_owned(),
        created_at: now,
        last_used: AtomicI64::new(now),
        busy: AtomicUsize::new(0),
        closing: watch::Sender::new(false),
        vm: RwLock::new(Some(LiveVm {
            vm,
            held: Held {
                _checkout: checkout,
                _pinned_trees: pinned_trees,
                _snapshot: guard,
                _slot: slot,
            },
        })),
        build_dirs: Mutex::new(build_dirs),
        checkpoints: Mutex::default(),
    });
    let sessions = &mut state.debug_hub.inner.state.lock().sessions;
    sessions.insert(id, session.clone());
    Ok(session)
}

/// The caller's live sessions of all jobs, since they share one quota. A `shld_` token sees those of
/// its job.
pub(crate) async fn list(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
) -> ApiResult<Vec<DebugSessionSummary>> {
    authorize_path(state, caller, project_path, job_id).await?;
    live_sessions(state, caller).await
}

async fn live_sessions(
    state: &AppState,
    caller: &DebugCaller,
) -> ApiResult<Vec<DebugSessionSummary>> {
    let mut live = Vec::new();
    for session in state.debug_hub.sessions() {
        let in_scope = match caller {
            DebugCaller::User(..) => true,
            DebugCaller::DebugToken(token) => {
                (&token.project_id, token.job_id) == (&session.project_id, session.job_id)
            }
        };
        if !in_scope || session.owner.id != caller.user().id {
            continue;
        }
        // Without one, the janitor is about to end the session.
        let project = project::Entity::find_by_id(session.project_id.clone());
        if let Some(project) = project.one(&state.db).await? {
            live.push(session.summary(state.debug_hub.options(), project.path));
        }
    }
    Ok(live)
}

/// The session `sid` of the job, if it is the caller's.
async fn lookup(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
) -> ApiResult<Arc<Session>> {
    let (project, _) = authorize_path(state, caller, project_path, job_id).await?;
    let session = state.debug_hub.session(sid).filter(|session| {
        session.project_id == project.id
            && session.job_id == job_id
            && session.owner.id == caller.user().id
    });
    let session = session.ok_or_else(|| {
        ApiError::not_found(
            "debug_session_not_found",
            format!("No active debug session {sid:?} for this job"),
        )
    })?;
    session.touch();
    Ok(session)
}

/// Does `request` in the session `sid`.
pub(crate) async fn call(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    request: SessionRequest,
) -> ApiResult<Value> {
    let session = lookup(state, caller, project_path, job_id, sid).await?;
    let failed = |code| move |error| vm_error(code, error);
    match request {
        SessionRequest::Exec(body) => {
            let result = session.exec(state, caller, body, |_| {}).await?;
            to_json(&result)
        }
        SessionRequest::ReadFile(path) => {
            let read = session.run(state, caller, async {
                let vm = session.vm().await?;
                let read = vm.read_file(&path, MAX_DEBUG_FILE_BYTES).await;
                read.map_err(failed("read_file_failed"))
            });
            let bytes = read.await?;
            let size = bytes.len();
            let (encoding, content) = match String::from_utf8(bytes) {
                Ok(text) => ("utf8", text),
                Err(error) => ("base64", BASE64.encode(error.into_bytes())),
            };
            Ok(json!({ "path": path, "encoding": encoding, "content": content, "size": size }))
        }
        SessionRequest::WriteFile(path, body) => {
            let bytes = match body.encoding.as_deref().unwrap_or("utf8") {
                "utf8" | "text" => body.content.into_bytes(),
                "base64" => BASE64.decode(body.content.trim()).map_err(|err| {
                    ApiError::bad_request("bad_base64", format!("Invalid base64 content: {err}"))
                })?,
                other => {
                    return Err(ApiError::bad_request(
                        "bad_encoding",
                        format!("Unsupported encoding {other:?} (expected utf8 or base64)"),
                    ));
                }
            };
            let write = session.run(state, caller, async {
                let vm = session.vm().await?;
                let written = vm.write_file(&path, &bytes, body.mode).await;
                written.map_err(failed("write_file_failed"))
            });
            write.await?;
            session.count(&state.db, "file_write_count").await;
            Ok(json!({ "path": path, "bytes_written": bytes.len() }))
        }
        SessionRequest::DeleteFile(path) => {
            let remove = session.run(state, caller, async {
                let vm = session.vm().await?;
                let removed = vm.remove_file(&path).await;
                removed.map_err(failed("delete_file_failed"))
            });
            remove.await?;
            session.count(&state.db, "file_write_count").await;
            Ok(json!({ "path": path }))
        }
        SessionRequest::ListDir(path) => {
            let list = session.run(state, caller, async {
                let vm = session.vm().await?;
                let listed = vm.list_dir(&path).await;
                listed.map_err(failed("list_dir_failed"))
            });
            let DebugDirListing { entries, truncated } = list.await?;
            Ok(json!({ "path": path, "entries": entries, "truncated": truncated }))
        }
        SessionRequest::Rebuild(body) => rebuild(state, caller, &session, body).await,
        SessionRequest::Checkpoint => checkpoint(state, caller, &session).await,
        SessionRequest::Reset(ResetBody { checkpoint_id }) => {
            let id = checkpoint_id.as_deref();
            let dirs = session
                .run_alone(state, caller, async |vm| {
                    vm.reset(id).await.map_err(failed("reset_failed"))?;
                    let dirs = vm.discover_build_dirs().await;
                    dirs.map_err(failed("reset_failed"))
                })
                .await?;
            *session.build_dirs.lock() = dirs.clone();
            let reset_to = id.unwrap_or("initial");
            Ok(json!({ "ok": true, "reset_to": reset_to, "build_dirs": dirs }))
        }
        SessionRequest::Diff => {
            let diff = session.run(state, caller, async {
                let vm = session.vm().await?;
                let diff = vm.diff_workspace().await;
                diff.map_err(failed("diff_failed"))
            });
            to_json(&diff.await?)
        }
        SessionRequest::Promote(body) => promote(state, caller, project_path, &session, body).await,
        SessionRequest::Close => {
            // Goes on without whoever wanted it.
            let _ = close(state, session, "closed").await;
            Ok(json!({ "closed": true, "session_id": sid }))
        }
    }
}

fn exec_request(body: ExecRequestBody) -> ApiResult<DebugExecRequest> {
    if body.argv.is_empty() {
        return Err(ApiError::bad_request(
            "empty_argv",
            "argv must not be empty",
        ));
    }
    let timeout = body.timeout_secs.unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS);
    Ok(DebugExecRequest {
        argv: body.argv,
        cwd: body.cwd,
        env: body.env.into_iter().collect(),
        drv_build_dir: body.drv_env.filter(|dir| !dir.is_empty()),
        stdin: body.stdin.map(String::into_bytes),
        timeout: Duration::from_secs(timeout.clamp(1, MAX_EXEC_TIMEOUT_SECS)),
        max_output_bytes: MAX_EXEC_OUTPUT_BYTES,
    })
}

async fn rebuild(
    state: &AppState,
    caller: &DebugCaller,
    session: &Session,
    body: RebuildBody,
) -> ApiResult<Value> {
    let timeout = body.timeout_secs.unwrap_or(DEFAULT_REBUILD_TIMEOUT_SECS);
    let timeout = Duration::from_secs(timeout.clamp(5, MAX_EXEC_TIMEOUT_SECS));
    let built = session
        .run(state, caller, async {
            let vm = session.vm().await?;
            let failed = |error| vm_error("rebuild_failed", error);
            let outcome = vm.rebuild(&body.targets, timeout).await.map_err(failed)?;
            let dirs = vm.discover_build_dirs().await.map_err(failed)?;
            Ok((outcome, dirs))
        })
        .await;
    session.count(&state.db, "exec_count").await;
    let (outcome, dirs) = built?;
    *session.build_dirs.lock() = dirs.clone();
    let status = CheckStatus::from(outcome.status);
    let graph = outcome.graph.as_ref().map(BuildGraph::from);
    Ok(json!({
        "passed": status == CheckStatus::Passed,
        "status": sea_orm::ActiveEnum::to_value(&status),
        "log": outcome.log,
        "failed_drvs": graph.as_ref().map(failed_nodes).unwrap_or_default(),
        "graph": graph,
        "build_dirs": dirs,
    }))
}

/// Saves a checkpoint if the disk budget has room for it once the failure snapshots that no session
/// uses are gone, which they then are as far as needed.
async fn checkpoint(state: &AppState, caller: &DebugCaller, session: &Session) -> ApiResult<Value> {
    let hub = &state.debug_hub;
    let id = session
        .run_alone(state, caller, async |vm| {
            let _alone = hub.inner.checkpointing.lock().await;
            let used = hub.checkpoint_bytes() + snapshots_in_use(state).await?;
            vm.limit_checkpoint(hub.snapshot_budget().saturating_sub(used));
            let id = vm.checkpoint().await;
            let id = id.map_err(|error| vm_error("checkpoint_failed", error))?;
            *session.checkpoints.lock() = Checkpoints {
                ids: vm.checkpoint_ids(),
                bytes: vm.checkpoint_bytes(),
            };
            Ok(id)
        })
        .await?;
    purge_snapshots(state, now_millis()).await?;
    Ok(json!({ "checkpoint_id": id, "checkpoints": session.checkpoints.lock().ids }))
}

/// What the failure snapshots that sessions can go back to take on disk.
async fn snapshots_in_use(state: &AppState) -> Result<u64, DbErr> {
    let used: Vec<i64> = {
        let hub = state.debug_hub.inner.state.lock();
        hub.snapshots.keys().copied().collect()
    };
    let mut bytes = 0;
    for job_id in used {
        let sql = "SELECT size_bytes FROM ci_debug_snapshots WHERE job_id = ?";
        let size: Option<i64> = scalar(&state.db, sql, [job_id.into()]).await?;
        bytes += size.map_or(0, |size| u64::try_from(size).unwrap_or(0));
    }
    Ok(bytes)
}

/// Commits `/workspace` changes via `server_commit` as a new Shelter Scratch Run.
async fn promote(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    session: &Session,
    body: PromoteBody,
) -> ApiResult<Value> {
    if !caller.can_promote_scratch() {
        return Err(ApiError::forbidden(
            "This debug token is read-only and cannot promote workspace changes to a scratch run",
        ));
    }
    let entries = session
        .run(state, caller, async {
            changed_entries(&*session.vm().await?).await
        })
        .await?;
    let parent = CommitId::try_from_hex(&session.commit_id)
        .ok_or_else(|| ApiError::bad_request("bad_commit", "Job commit ID is malformed"))?;
    let mut change_id = [0u8; 16];
    getrandom::fill(&mut change_id).map_err(ApiError::internal)?;
    let change_id = ChangeId::new(change_id.to_vec());
    let description = body.description.as_deref().map(str::trim);
    let description = match description {
        Some(text) if !text.is_empty() => text.to_owned(),
        _ => format!("debug fix for CI job #{}", session.job_id),
    };
    let commit = NewCommit {
        parent,
        files: Vec::new(),
        description,
        change_id: Some(change_id.clone()),
    };
    let snapshot = state.registry.snapshot(project_path).await?;
    let user = caller.user();
    let written = server_commit::write_entries(state, &snapshot, user, commit, entries).await?;
    let commit_id = written.id.hex();
    let request = CreateScratchRunRequest {
        commit_id: commit_id.clone(),
        change_id: change_id.hex(),
        // A fixed effect is tried where the session can't: with recorded requests, as a dry run.
        run_effects: body.run_effects || session.effect.is_some(),
        effect: session.effect.clone(),
        packs: written.packs,
    };
    let scratch = ci_scratch::create_scratch_run(state, user, project_path, request).await?;
    let values = [
        scratch.id.into(),
        now_millis().into(),
        session.id.as_str().into(),
    ];
    let promoted = "UPDATE ci_debug_sessions SET promoted_scratch_id = ?, last_activity_at = ? WHERE session_id = ?";
    session.audit(&state.db, promoted, values).await;
    Ok(json!({
        "scratch_run_id": scratch.id,
        "job_id": scratch.job_id,
        "commit_id": commit_id,
        "url": scratch.url,
        "jj_bring_back_command": scratch.jj_bring_back_command,
    }))
}

/// What `/workspace` changes, as entries of a commit on the job's.
async fn changed_entries(vm: &DebugVm) -> ApiResult<Vec<(RepoPathBuf, Entry)>> {
    let failed = |error| vm_error("promote_failed", error);
    let diff = vm.diff_workspace().await.map_err(failed)?;
    check_promotable(&diff)?;
    let mut room = MAX_PROMOTE_BYTES as usize;
    let mut entries = Vec::with_capacity(diff.changes.len());
    for change in diff.changes {
        let path = RepoPathBuf::from_internal_string(change.path.as_str())
            .map_err(|err| ApiError::bad_request("bad_file_path", err.to_string()))?;
        let entry = match (change.kind.as_str(), change.file_type) {
            ("removed", _) => Entry::Removed,
            (_, DebugFileType::Symlink) => Entry::Symlink {
                target: change.target.ok_or_else(|| {
                    ApiError::bad_request("bad_file", format!("{} has no target", change.path))
                })?,
            },
            (_, DebugFileType::File) => {
                // The VM may have given wrong sizes, or the file may have grown since.
                if room == 0 {
                    return Err(too_much_to_promote());
                }
                let guest_path = format!("/workspace/{}", change.path);
                let data = vm.read_file(&guest_path, room.min(MAX_DEBUG_FILE_BYTES));
                let data = data.await.map_err(failed)?;
                room -= data.len();
                Entry::File {
                    contents: Bytes::from(data),
                    executable: change.executable,
                }
            }
        };
        entries.push((path, entry));
    }
    Ok(entries)
}

fn too_much_to_promote() -> ApiError {
    ApiError::too_large(format!(
        "The changes are larger than {} MiB, the most that a promotion takes",
        MAX_PROMOTE_BYTES >> 20
    ))
}

/// Refuses changes that the server should not read, by what the VM says of them.
fn check_promotable(diff: &DebugWorkspaceDiff) -> ApiResult<()> {
    if diff.changes.is_empty() {
        return Err(ApiError::bad_request(
            "no_changes",
            "No files were modified in /workspace",
        ));
    }
    if diff.changes_truncated || diff.changes.len() > MAX_PROMOTE_FILES {
        return Err(ApiError::too_large(format!(
            "More than {MAX_PROMOTE_FILES} files changed, the most that a promotion takes. \
             Delete build output, or list it in a .gitignore"
        )));
    }
    let read = |change: &&playpen_nix::DebugWorkspaceChange| {
        change.kind != "removed" && change.file_type == DebugFileType::File
    };
    let mut total = 0u64;
    for change in diff.changes.iter().filter(read) {
        if change.size > MAX_DEBUG_FILE_BYTES as u64 {
            return Err(ApiError::too_large(format!(
                "{} is larger than {} MiB, the most that a promotion takes of one file",
                change.path,
                MAX_DEBUG_FILE_BYTES >> 20
            )));
        }
        total = total.saturating_add(change.size);
    }
    if total > MAX_PROMOTE_BYTES {
        return Err(too_much_to_promote());
    }
    Ok(())
}

/// Ends `session`, in a task that goes on if nobody waits for it, and records it as `status`.
fn close(state: &AppState, session: Arc<Session>, status: &'static str) -> JoinHandle<()> {
    // Before the task runs, so that nothing new starts.
    session.closing.send_replace(true);
    let state = state.clone();
    tokio::spawn(async move {
        session.shut_down().await;
        let now = now_millis();
        let ended = "UPDATE ci_debug_sessions SET status = ?, ended_at = ?, last_activity_at = ?
             WHERE session_id = ? AND ended_at IS NULL";
        let values = [
            status.into(),
            now.into(),
            now.into(),
            session.id.as_str().into(),
        ];
        session.audit(&state.db, ended, values).await;
        let sessions = &mut state.debug_hub.inner.state.lock().sessions;
        sessions.remove(&session.id);
    })
}

/// Starts to end the sessions of the deleted job `job_id`, and gives the tasks that do.
pub(super) fn close_job(state: &AppState, job_id: i64) -> Vec<JoinHandle<()>> {
    let sessions = state.debug_hub.sessions().into_iter();
    sessions
        .filter(|session| session.job_id == job_id)
        .map(|session| close(state, session, "deleted"))
        .collect()
}

/// Starts to end the sessions that are idle, too old, or whose user may no longer debug the job. It
/// does not wait for their VMs.
pub(super) async fn reap(state: &AppState) {
    let options = state.debug_hub.options();
    let reached = |since: i64, secs: u64| {
        let millis = u64::try_from(now_millis().saturating_sub(since)).unwrap_or(0);
        millis >= secs.saturating_mul(1000)
    };
    for session in state.debug_hub.sessions() {
        if session.is_closing() {
            continue;
        }
        let idle = session.busy.load(Ordering::Relaxed) == 0
            && reached(
                session.last_used.load(Ordering::Relaxed),
                options.ci_debug_idle_secs,
            );
        let status = if idle || reached(session.created_at, options.ci_debug_session_secs) {
            "expired"
        } else {
            let owner = DebugCaller::User(session.owner.clone(), None);
            let access = recheck(state, &owner, &session.project_id, session.job_id);
            match tokio::time::timeout(REAP_CHECK_LIMIT, access).await {
                Ok(Err(refusal)) if !refusal.status.is_server_error() => "revoked",
                Ok(Ok(())) => continue,
                unknown => {
                    tracing::warn!(session_id = %session.id, ?unknown, "could not check a debug session's access");
                    continue;
                }
            }
        };
        tracing::info!(session_id = %session.id, job_id = session.job_id, status, "ending a debug VM");
        drop(close(state, session, status));
    }
}

/// Runs a command inside an active debug VM and streams its output as Server-Sent Events: `stdout`
/// and `stderr` with `data`, then `exit` with the whole result, or `error`. It ends with the client.
pub(super) async fn exec_events(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    body: ExecRequestBody,
) -> ApiResult<Response> {
    let session = lookup(state, caller, project_path, job_id, sid).await?;
    // The command's output limit is that of the queue too.
    let (events, queue) = mpsc::unbounded_channel::<Result<SseEvent, std::convert::Infallible>>();
    let (state, caller) = (state.clone(), caller.clone());
    tokio::spawn(async move {
        let send = |event: &str, data: Value| {
            let _ = events.send(Ok(SseEvent::default().event(event).data(data.to_string())));
        };
        let exec = session.exec(&state, &caller, body, |chunk| match chunk {
            DebugStreamChunk::Stdout(text) => send("stdout", json!({ "data": text })),
            DebugStreamChunk::Stderr(text) => send("stderr", json!({ "data": text })),
        });
        let result = tokio::select! {
            result = exec => result.and_then(|result| to_json(&result)),
            () = events.closed() => return,
        };
        match result {
            Ok(result) => send("exit", result),
            Err(error) => send(
                "error",
                json!({ "code": error.code, "message": error.message }),
            ),
        }
    });
    Ok(Sse::new(UnboundedReceiverStream::new(queue))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

/// Attaches an interactive terminal: `WS .../debug-sessions/{sid}/tty`.
pub(super) async fn attach_terminal(
    state: &AppState,
    caller: &DebugCaller,
    project_path: &ProjectPath,
    job_id: i64,
    sid: &str,
    query: &QueryPairs,
    ws: Option<WebSocketUpgrade>,
) -> ApiResult<Response> {
    let session = lookup(state, caller, project_path, job_id, sid).await?;
    let Some(ws) = ws else {
        let message = json!({
            "code": "upgrade_required",
            "message": "WebSocket upgrade required for TTY endpoint",
        });
        let mut response = (StatusCode::UPGRADE_REQUIRED, Json(message)).into_response();
        let headers = response.headers_mut();
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
        return Ok(response);
    };
    let size = |name: &str, default: u16| {
        let value = param(query, name).and_then(|value| value.parse().ok());
        value.unwrap_or(default)
    };
    let (cols, rows) = (size("cols", 100), size("rows", 30));
    let drv_env = param(query, "drv_env")
        .filter(|dir| !dir.is_empty())
        .map(str::to_owned);
    session.count(&state.db, "terminal_count").await;
    let (state, caller) = (state.clone(), caller.clone());
    let ws = ws.max_message_size(MAX_TERMINAL_MESSAGE_BYTES);
    Ok(ws.on_upgrade(async move |mut socket| {
        let terminal = serve_terminal(&mut socket, &session, cols, rows, drv_env.as_deref());
        let ended = tokio::select! {
            biased;
            () = session.ended() => Err(session_closed()),
            error = access_ends(&state, &caller, &session.project_id, session.job_id) => Err(error),
            ended = terminal => ended,
        };
        let goodbye = async {
            if let Err(error) = ended {
                let frame =
                    json!({ "type": "error", "code": error.code, "message": error.message });
                socket
                    .send(WsMessage::Text(frame.to_string().into()))
                    .await?;
            }
            socket.send(WsMessage::Close(None)).await
        };
        // The client may be gone, or not read.
        let _ = tokio::time::timeout(Duration::from_secs(5), goodbye).await;
    }))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientTtyFrame {
    Stdin { data: String },
    Resize { cols: u16, rows: u16 },
    Signal { signal: i32 },
}

/// Connects `socket` to a new shell until either ends.
async fn serve_terminal(
    socket: &mut WebSocket,
    session: &Session,
    cols: u16,
    rows: u16,
    drv_env: Option<&str>,
) -> ApiResult<()> {
    let spawned = session.vm().await?.spawn_pty(cols, rows, drv_env).await;
    let mut process = spawned.map_err(|error| vm_error("terminal_failed", error))?;
    let stdin = process.stdin();
    let (mut to_client, mut from_client) = socket.split();
    let (control, mut controls) = mpsc::channel(16);
    // Apart from the output, which must flow while the shell takes no input.
    let input = async {
        while let Some(Ok(message)) = from_client.next().await {
            session.touch();
            let bytes = match message {
                WsMessage::Binary(bytes) => bytes,
                WsMessage::Text(text) => match serde_json::from_str(&text) {
                    Ok(ClientTtyFrame::Stdin { data }) => data.into(),
                    Ok(frame) => {
                        let _ = control.send(frame).await;
                        continue;
                    }
                    Err(error) => {
                        return Err(ApiError::bad_request("bad_frame", error.to_string()));
                    }
                },
                WsMessage::Close(_) => break,
                WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            };
            if stdin.write(&bytes).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    let output = async {
        let mut text = Utf8Stream::default();
        loop {
            let event = tokio::select! {
                Some(frame) = controls.recv() => {
                    let done = match frame {
                        ClientTtyFrame::Resize { cols, rows } => {
                            process.resize(rows.clamp(5, 200), cols.clamp(20, 400)).await
                        }
                        ClientTtyFrame::Signal { signal } => process.signal(signal).await,
                        ClientTtyFrame::Stdin { .. } => Ok(()),
                    };
                    done.map_err(|error| vm_error("terminal_failed", error.into()))?;
                    continue;
                }
                event = process.next() => event,
            };
            let (frame, last) = match event {
                Ok(Some(playpen::Output::Stdout(bytes) | playpen::Output::Stderr(bytes))) => {
                    session.touch();
                    let text = text.push(&bytes);
                    if text.is_empty() {
                        continue;
                    }
                    (json!({ "type": "stdout", "data": text }), false)
                }
                Ok(None) => {
                    let status = process.status();
                    let (code, signal) = (
                        status.and_then(|status| status.code),
                        status.and_then(|status| status.signal),
                    );
                    (
                        json!({ "type": "exit", "code": code, "signal": signal }),
                        true,
                    )
                }
                // Also after a rewind, which replaces the VM.
                Err(error) => {
                    let message = format!("The terminal's VM is gone: {error}");
                    return Err(ApiError::conflict("terminal_lost", message));
                }
            };
            let sent = to_client.send(WsMessage::Text(frame.to_string().into()));
            if sent.await.is_err() || last {
                return Ok(());
            }
        }
    };
    tokio::select! {
        ended = input => ended,
        ended = output => ended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use playpen_nix::DebugWorkspaceChange;

    use crate::tests::fixture::ProjectFixture;

    #[tokio::test]
    async fn a_session_does_a_limited_number_of_things_at_once() {
        let f = ProjectFixture::new("alice/debug").await;
        let caller = DebugCaller::User(f.alice.user.clone(), None);
        let session = Session {
            id: "dbg_1".into(),
            project_id: crate::server::proposals::rows::project_id(&*f.project().await),
            job_id: 1,
            commit_id: String::new(),
            owner: f.alice.user.clone(),
            mode: "cold_boot",
            effect: None,
            failed_drvs: Vec::new(),
            notice: None,
            preparation_log: String::new(),
            created_at: 0,
            last_used: AtomicI64::new(0),
            busy: AtomicUsize::new(0),
            closing: watch::Sender::new(false),
            vm: RwLock::new(None),
            build_dirs: Mutex::default(),
            checkpoints: Mutex::default(),
        };
        let endless = || session.run(&f.state, &caller, std::future::pending::<ApiResult<()>>());
        let mut running: Vec<_> = (0..MAX_REQUESTS).map(|_| Box::pin(endless())).collect();
        for request in &mut running {
            assert!(request.now_or_never().is_none());
        }
        for _ in 0..2 {
            let refused = endless().now_or_never().unwrap().unwrap_err();
            assert_eq!(refused.code, "session_busy");
        }
        running.pop();
        let next = session.run(&f.state, &caller, async { Ok(1) });
        assert_eq!(next.await.unwrap(), 1);
    }

    #[test]
    fn a_promotion_has_limits_that_are_checked_before_a_file_is_read() {
        let change = |index: usize, size: u64| DebugWorkspaceChange {
            path: format!("file-{index}"),
            kind: "added".into(),
            file_type: DebugFileType::File,
            executable: false,
            size,
            target: None,
        };
        let refusal = |changes: Vec<DebugWorkspaceChange>, changes_truncated: bool| {
            let diff = DebugWorkspaceDiff {
                diff: String::new(),
                truncated: false,
                changes,
                changes_truncated,
            };
            check_promotable(&diff).err().map(|error| error.message)
        };
        let files = |count: usize, size: u64| (0..count).map(|index| change(index, size)).collect();
        assert_eq!(refusal(files(MAX_PROMOTE_FILES, 1), false), None);
        assert_eq!(refusal(files(8, 4 << 20), false), None);
        // One 4 MiB file with thousands of names.
        assert!(
            refusal(files(5_000, 4 << 20), false)
                .unwrap()
                .contains("2000 files")
        );
        assert!(
            refusal(files(9, 4 << 20), false)
                .unwrap()
                .contains("32 MiB")
        );
        assert!(
            refusal(files(1, (4 << 20) + 1), false)
                .unwrap()
                .contains("file-0")
        );
        // The rest of the changes would be missing from the commit.
        assert!(refusal(files(1, 1), true).is_some());
        // What is not read has no limit.
        let mut removed = change(0, 1 << 40);
        removed.kind = "removed".into();
        assert_eq!(refusal(vec![removed], false), None);
    }
}
