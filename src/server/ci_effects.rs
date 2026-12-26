//! Hercules CI effects runtime, per-bookmark queue, state API (`shelter.internal`), and private
//! effect-closure store (`agent-docs/nix-forge-plan.md` §6).
//!
//! Effects run after trunk (or configured deploy-bookmark) builds pass, serialized one at a time
//! per `(project_id, bookmark)`. When a newer push lands, older queued effects on that bookmark
//! are marked `superseded` unless the effect sets `noSupersede = true`.
//!
//! Effects NEVER automatically retry on crash or lease timeout (`max_attempts = 1`); maintainers
//! must manually trigger a retry.

use std::collections::BTreeSet;
use std::fmt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::CheckStatus;
use crate::server::ci_automation::FlakeOutput;
use crate::server::ci_schedules::ScheduleWhen;
use crate::server::entities::project;
use crate::server::enums::ProjectSecretKind;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::secrets::DecryptedSecret;
use crate::server::ssh_ca::{self, EffectiveDeploySettings, EphemeralSshAgentBuilder};
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, ProjectSecretId};

/// Maximum state file size accepted by `PUT /api/v1/current-task/state/<name>/data` (16 MiB).
const MAX_STATE_BYTES: usize = 16 << 20;

/// Metadata parsed from an effect output's `fingerprint` JSON in `manifest.nix`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectManifestMeta {
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub is_effect: bool,
    #[serde(default)]
    pub no_supersede: bool,
    #[serde(default)]
    pub when: Option<serde_json::Value>,
}

/// Structured result stored in `sandbox_jobs.result_json` for an effect execution.
#[treat::schema]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EffectResultSummary {
    pub exit_code: Option<i32>,
    pub duration_ms: i64,
    #[form(sensitive)]
    pub secrets_used: Vec<String>,
    pub hosts_used: Vec<String>,
    /// Names of `file`-kind secrets whose real values entered the VM.
    #[form(sensitive)]
    pub enters_vm_secrets: Vec<String>,
    pub ssh_sign_count: i64,
    pub ca_key_id: Option<String>,
}

/// View of a single effect run returned to the UI / REST API.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectRunView {
    pub id: i64,
    pub effect_name: String,
    pub bookmark: Option<String>,
    pub commit_id: String,
    pub status: String,
    pub no_supersede: bool,
    pub target_system: String,
    pub log: Option<String>,
    pub result: Option<EffectResultSummary>,
}

/// One placeholder-substituting HTTP credential rule for an effect sandbox.
#[derive(Clone)]
pub struct EffectHttpRule {
    pub rule_id: String,
    pub secret_id: Option<ProjectSecretId>,
    pub secret_name: String,
    pub host: String,
    pub header: Option<String>,
    pub placeholder: String,
    pub real_value: String,
    pub allow_plain_http: bool,
}

impl fmt::Debug for EffectHttpRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EffectHttpRule")
            .field("rule_id", &self.rule_id)
            .field("secret_name", &self.secret_name)
            .field("host", &self.host)
            .field("header", &self.header)
            .field("placeholder", &self.placeholder)
            .field("real_value", &"<redacted>")
            .finish()
    }
}

/// Built secrets plan for an effect run: guest-visible `HERCULES_CI_SECRETS_JSON` plus host-side
/// proxy substitution rules and fallback SSH keys.
#[derive(Clone, Debug)]
pub struct EffectSecretsPlan {
    pub secrets_json: String,
    pub http_rules: Vec<EffectHttpRule>,
    pub fallback_ssh_keys: Vec<(ProjectSecretId, String, String)>,
    pub enters_vm_secrets: Vec<String>,
}

fn random_token(prefix: &str) -> anyhow::Result<String> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).context("generate random effect token")?;
    Ok(format!("{prefix}{}", hex::encode(bytes)))
}

/// Builds `HERCULES_CI_SECRETS_JSON` and host-side proxy rules for an effect run.
///
/// - `hercules-ci` state API token is always injected as an opaque placeholder substituted by
///   Playpen's proxy only on requests to `shelter.internal`.
/// - `HttpHeader` secrets are emitted ONLY as per-job opaque placeholders (`shlsec_<hex>`) paired
///   with placeholder-substituting `CredentialRule`s on their allowed hosts.
/// - `SshKey` secrets are returned separately for the host-side `EphemeralSshAgent` and never
///   written into `HERCULES_CI_SECRETS_JSON`.
/// - `File` secrets are written into `HERCULES_CI_SECRETS_JSON` and recorded in `enters_vm_secrets`.
pub(crate) fn build_effect_secrets_plan(
    secrets: &[DecryptedSecret],
    state_api_token: &str,
    dry_run: bool,
) -> anyhow::Result<EffectSecretsPlan> {
    let mut root = serde_json::Map::new();
    let mut http_rules = Vec::new();
    let mut fallback_ssh_keys = Vec::new();
    let mut enters_vm_secrets = Vec::new();

    // Always provide the `hercules-ci` secret backed by a per-job placeholder targeting
    // `shelter.internal` (plain HTTP over the Unix-socket Route).
    let state_placeholder = random_token("shlsec_")?;
    root.insert(
        "hercules-ci".to_owned(),
        serde_json::json!({
            "kind": "Secret",
            "data": { "token": state_placeholder },
        }),
    );
    http_rules.push(EffectHttpRule {
        rule_id: "internal:hercules-ci".to_owned(),
        secret_id: None,
        secret_name: "hercules-ci".to_owned(),
        host: "shelter.internal".to_owned(),
        header: Some("authorization".to_owned()),
        placeholder: state_placeholder,
        real_value: state_api_token.to_owned(),
        allow_plain_http: true,
    });

    for sec in secrets {
        match sec.kind {
            ProjectSecretKind::HttpHeader => {
                let effective_value = if dry_run {
                    match sec.dry_run_value.as_deref().filter(|v| !v.is_empty()) {
                        Some(v) => v.to_owned(),
                        // Decision #7: missing dry-run value omits credential & denies egress.
                        None => continue,
                    }
                } else {
                    sec.value.clone()
                };
                let placeholder = random_token("shlsec_")?;
                root.insert(
                    sec.name.clone(),
                    serde_json::json!({
                        "kind": "Secret",
                        "data": {
                            "token": placeholder,
                            "value": placeholder,
                        },
                    }),
                );
                for (idx, host) in sec.allowed_hosts.iter().enumerate() {
                    http_rules.push(EffectHttpRule {
                        rule_id: format!("{}:{idx}", sec.id.as_str()),
                        secret_id: Some(sec.id.clone()),
                        secret_name: sec.name.clone(),
                        host: host.clone(),
                        header: sec.header_name.clone(),
                        placeholder: placeholder.clone(),
                        real_value: effective_value.clone(),
                        allow_plain_http: false,
                    });
                }
            }
            ProjectSecretKind::SshKey => {
                if !dry_run {
                    fallback_ssh_keys.push((sec.id.clone(), sec.name.clone(), sec.value.clone()));
                }
            }
            ProjectSecretKind::File => {
                let effective_value = if dry_run {
                    match sec.dry_run_value.as_deref().filter(|v| !v.is_empty()) {
                        Some(v) => v.to_owned(),
                        None => continue,
                    }
                } else {
                    sec.value.clone()
                };
                let data_val = serde_json::from_str::<serde_json::Value>(&effective_value)
                    .ok()
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| serde_json::json!({ "value": effective_value }));
                root.insert(
                    sec.name.clone(),
                    serde_json::json!({
                        "kind": "Secret",
                        "data": data_val,
                    }),
                );
                enters_vm_secrets.push(sec.name.clone());
            }
        }
    }

    let secrets_json = serde_json::to_string_pretty(&serde_json::Value::Object(root))
        .context("serialize HERCULES_CI_SECRETS_JSON")?;
    Ok(EffectSecretsPlan {
        secrets_json,
        http_rules,
        fallback_ssh_keys,
        enters_vm_secrets,
    })
}

// ---------------------------------------------------------------------------
// Private effect-closure store (separate from public `/nix-cache`)
// ---------------------------------------------------------------------------

/// Root directory holding private staged effect closures for `project_id`, isolated from the
/// public project Nix binary cache so NixOS configs and deploy scripts are never exposed publicly.
pub(crate) fn effect_closure_dir(data_dir: &Path, project_id: &ProjectId) -> PathBuf {
    data_dir.join("effect-closures").join(project_id.as_str())
}

/// Root directory holding Hercules CI state files for `project_id`.
pub(crate) fn effect_state_dir(data_dir: &Path, project_id: &ProjectId) -> PathBuf {
    data_dir.join("effect-state").join(project_id.as_str())
}

fn valid_state_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.contains("..")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

// ---------------------------------------------------------------------------
// Hercules CI state API (`shelter.internal` Unix-socket Route server)
// ---------------------------------------------------------------------------

/// Minimal HTTP/1.1 server bound to a host Unix socket (`0600`) serving
/// `GET/PUT /api/v1/current-task/state/<name>/data` behind Playpen's `Route::new("shelter.internal", ...)`.
pub struct EffectStateServer {
    socket_path: PathBuf,
    _dir: tempfile::TempDir,
    task: AbortHandle,
}

impl Drop for EffectStateServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl EffectStateServer {
    pub fn start(
        data_dir: &Path,
        project_id: &ProjectId,
        expected_bearer: String,
    ) -> anyhow::Result<Self> {
        let state_root = effect_state_dir(data_dir, project_id);
        std::fs::create_dir_all(&state_root)
            .with_context(|| format!("create effect state dir {}", state_root.display()))?;
        let dir = tempfile::Builder::new()
            .prefix("shelter-effect-state-")
            .tempdir()
            .context("create temp dir for effect state socket")?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .context("chmod effect state socket dir 0700")?;
        let socket_path = dir.path().join("state.sock");
        let listener = UnixListener::bind(&socket_path).context("bind effect state Unix socket")?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .context("chmod effect state socket 0600")?;

        let expected = Arc::new(expected_bearer);
        let root = Arc::new(state_root);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let exp = Arc::clone(&expected);
                let rt = Arc::clone(&root);
                tokio::spawn(async move {
                    let _ = handle_state_http_conn(stream, &rt, &exp).await;
                });
            }
        })
        .abort_handle();

        Ok(Self {
            socket_path,
            _dir: dir,
            task,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

async fn write_http_response(
    stream: &mut UnixStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.flush().await
}

async fn handle_state_http_conn(
    stream: UnixStream,
    state_root: &Path,
    expected_bearer: &str,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        let mut s = reader.into_inner();
        return write_http_response(&mut s, "400 Bad Request", "text/plain", b"bad request").await;
    }
    let method = parts[0].to_owned();
    let target = parts[1].to_owned();

    let mut auth_header: Option<String> = None;
    let mut content_length: usize = 0;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("authorization") {
                auth_header = Some(v.trim().to_owned());
            } else if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }

    let expected_auth = format!("Bearer {expected_bearer}");
    let authorized = auth_header
        .as_deref()
        .is_some_and(|got| constant_time_eq(got.as_bytes(), expected_auth.as_bytes()));
    if !authorized {
        let mut s = reader.into_inner();
        return write_http_response(&mut s, "401 Unauthorized", "text/plain", b"unauthorized")
            .await;
    }

    let path_only = target.split('?').next().unwrap_or(&target);
    let state_name = path_only
        .strip_prefix("/api/v1/current-task/state/")
        .and_then(|rest| rest.strip_suffix("/data"));
    let Some(name) = state_name.filter(|n| valid_state_name(n)) else {
        let mut s = reader.into_inner();
        return write_http_response(
            &mut s,
            "400 Bad Request",
            "text/plain",
            b"invalid state name",
        )
        .await;
    };

    let file_path = state_root.join(name);
    match method.as_str() {
        "GET" => {
            let mut s = reader.into_inner();
            match tokio::fs::read(&file_path).await {
                Ok(bytes) => {
                    write_http_response(&mut s, "200 OK", "application/octet-stream", &bytes).await
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    write_http_response(&mut s, "404 Not Found", "text/plain", b"not found").await
                }
                Err(_) => {
                    write_http_response(
                        &mut s,
                        "500 Internal Server Error",
                        "text/plain",
                        b"read error",
                    )
                    .await
                }
            }
        }
        "PUT" => {
            if content_length > MAX_STATE_BYTES {
                let mut s = reader.into_inner();
                return write_http_response(
                    &mut s,
                    "413 Payload Too Large",
                    "text/plain",
                    b"state too large",
                )
                .await;
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).await?;
            let mut s = reader.into_inner();
            let tmp = state_root.join(format!(".{name}.tmp.{}", now_millis()));
            if tokio::fs::write(&tmp, &body).await.is_ok()
                && tokio::fs::rename(&tmp, &file_path).await.is_ok()
            {
                write_http_response(&mut s, "200 OK", "application/json", b"{\"ok\":true}").await
            } else {
                let _ = tokio::fs::remove_file(&tmp).await;
                write_http_response(
                    &mut s,
                    "500 Internal Server Error",
                    "text/plain",
                    b"write error",
                )
                .await
            }
        }
        _ => {
            let mut s = reader.into_inner();
            write_http_response(
                &mut s,
                "405 Method Not Allowed",
                "text/plain",
                b"method not allowed",
            )
            .await
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// Queueing, superseding, and scheduled triggers
// ---------------------------------------------------------------------------

/// Parses manifest `kind == "effects"` outputs, syncs `onSchedule` effects into `ci_schedules`,
/// and queues push effects if `bookmark` is in the project's configured `deploy_bookmarks`.
///
/// Marks older `queued` effects on `(project_id, bookmark)` with `no_supersede = 0` as
/// `superseded`.
pub(crate) async fn enqueue_effects_for_push(
    state: &AppState,
    project_id: &ProjectId,
    bookmark: &str,
    commit_id: &str,
    seq_key: &str,
    outputs: &[FlakeOutput],
) -> ApiResult<usize> {
    let Some(project_row) = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await?
    else {
        return Ok(0);
    };
    let settings = ssh_ca::effective_deploy_settings(&state.db, &project_row).await?;
    let now = now_millis();

    let mut push_effects: Vec<(&FlakeOutput, EffectManifestMeta)> = Vec::new();
    for out in outputs {
        if out.kind != "effects" || out.error.is_some() || out.derivation.is_none() {
            continue;
        }
        let meta: EffectManifestMeta = out
            .fingerprint
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        if let Some(when_val) = &meta.when {
            if let Some(when) = ScheduleWhen::from_hercules_json(when_val) {
                let _ = super::ci_schedules::upsert_schedule(
                    &state.db,
                    project_id,
                    "hercules_effect",
                    &out.name,
                    &when,
                    true,
                    now,
                )
                .await;
            }
        } else {
            push_effects.push((out, meta));
        }
    }

    if push_effects.is_empty() || !settings.deploy_bookmarks.iter().any(|b| b == bookmark) {
        return Ok(0);
    }

    // Supersede older queued effects on this `(project_id, bookmark)` unless opted out.
    state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs
             SET status = 'superseded'
             WHERE project_id = ? AND kind = 'effect' AND bookmark = ?
               AND status = 'queued' AND no_supersede = 0",
            [project_id.as_str().into(), bookmark.into()],
        ))
        .await?;

    let mut queued = 0usize;
    for (out, meta) in push_effects {
        let system = out.system.as_deref().unwrap_or("x86_64-linux");
        let job_key = format!("{seq_key}:{bookmark}:{}", out.name);
        let res = state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs
                     (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name, no_supersede)
                 VALUES (?, 'effect', ?, ?, ?, ?, ?, ?)
                 ON CONFLICT (project_id, kind, job_key) DO NOTHING",
                [
                    project_id.as_str().into(),
                    job_key.into(),
                    commit_id.into(),
                    system.into(),
                    bookmark.into(),
                    out.name.as_str().into(),
                    i64::from(meta.no_supersede).into(),
                ],
            ))
            .await?;
        if res.rows_affected() > 0 {
            queued += 1;
        }
    }
    if queued > 0 {
        state.runner_hub.notify_jobs();
    }
    Ok(queued)
}

/// Enqueues one scheduled Hercules CI effect on `bookmark` at `commit_id`.
pub(crate) async fn enqueue_scheduled_effect(
    state: &AppState,
    project_id: &ProjectId,
    bookmark: &str,
    commit_id: &str,
    effect_name: &str,
    now_ms: i64,
) -> ApiResult<bool> {
    let job_key = format!("sched:{now_ms}:{bookmark}:{effect_name}");
    let res = state
        .db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name, no_supersede)
             VALUES (?, 'effect', ?, ?, 'x86_64-linux', ?, ?, 0)
             ON CONFLICT (project_id, kind, job_key) DO NOTHING",
            [
                project_id.as_str().into(),
                job_key.into(),
                commit_id.into(),
                bookmark.into(),
                effect_name.into(),
            ],
        ))
        .await?;
    if res.rows_affected() > 0 {
        state.runner_hub.notify_jobs();
        return Ok(true);
    }
    Ok(false)
}

// ---------------------------------------------------------------------------
// Local server effects pool (Playpen Sandbox + 4th vsock SSH agent)
// ---------------------------------------------------------------------------

/// Spawns the server's own serialized effects pool when local CI (`--ci-vmm` + `--ci-image`) is
/// enabled. Runs at most one effect per `(project_id, bookmark)` at a time, using a dedicated
/// Playpen `Runtime` with `enable_ssh_agent = true`.
pub(crate) fn spawn_local_pool(state: AppState) {
    if state.ci.is_none() {
        return;
    }
    tokio::spawn(async move {
        loop {
            match run_next_local_effect(&state).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(err) => tracing::warn!(%err, "local effects pool tick failed"),
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}

#[derive(FromQueryResult)]
struct EffectJobRow {
    id: i64,
    project_id: ProjectId,
    job_key: String,
    commit_id: String,
    #[allow(dead_code)]
    bookmark: Option<String>,
    effect_name: Option<String>,
}

async fn run_next_local_effect(state: &AppState) -> Result<bool, DbErr> {
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    let local_sys = "aarch64-linux";
    #[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
    let local_sys = "x86_64-linux";

    // Pick oldest queued effect whose `(project_id, bookmark)` has no running effect.
    let Some(job) = EffectJobRow::find_by_statement(statement(
        "SELECT id, project_id, job_key, commit_id, bookmark, effect_name
         FROM sandbox_jobs j
         WHERE j.kind = 'effect' AND j.status = 'queued'
           AND j.target_system = ? AND j.required_labels = '[]'
           AND NOT EXISTS (
               SELECT 1 FROM sandbox_jobs r
               WHERE r.project_id = j.project_id AND r.kind = 'effect'
                 AND COALESCE(r.bookmark, '') = COALESCE(j.bookmark, '')
                 AND r.status = 'running'
           )
         ORDER BY j.id ASC LIMIT 1",
        [local_sys.into()],
    ))
    .one(&state.db)
    .await?
    else {
        return Ok(false);
    };

    let claimed = state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET status = 'running', attempt = attempt + 1
             WHERE id = ? AND status = 'queued'",
            [job.id.into()],
        ))
        .await?;
    if claimed.rows_affected() == 0 {
        return Ok(true);
    }

    let (status, log, result_json) = execute_local_effect(state, &job).await;
    let status_val = sea_orm::ActiveEnum::to_value(&status);
    state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET status = ?, log = ?, result_json = ? WHERE id = ?",
            [
                status_val.into(),
                log.into(),
                result_json.into(),
                job.id.into(),
            ],
        ))
        .await?;
    Ok(true)
}

async fn execute_local_effect(
    state: &AppState,
    job: &EffectJobRow,
) -> (CheckStatus, String, Option<String>) {
    let started = std::time::Instant::now();
    let project_row = match project::Entity::find_by_id(job.project_id.clone())
        .one(&state.db)
        .await
    {
        Ok(Some(p)) => p,
        Ok(None) => {
            return (
                CheckStatus::Error,
                "Project no longer exists.".to_owned(),
                None,
            );
        }
        Err(err) => return (CheckStatus::Error, format!("DB error: {err}"), None),
    };
    let settings = match ssh_ca::effective_deploy_settings(&state.db, &project_row).await {
        Ok(s) => s,
        Err(err) => return (CheckStatus::Error, err.message, None),
    };
    let scheduled = job.job_key.starts_with("sched:");
    let decrypted =
        match crate::server::secrets::decrypt_for_job(state, &job.project_id, scheduled).await {
            Ok(s) => s,
            Err(err) => {
                return (
                    CheckStatus::Error,
                    format!("Failed to decrypt project secrets: {err:#}"),
                    None,
                );
            }
        };
    let state_token = match random_token("shlst_") {
        Ok(t) => t,
        Err(err) => return (CheckStatus::Error, format!("{err:#}"), None),
    };
    let plan = match build_effect_secrets_plan(&decrypted, &state_token, false) {
        Ok(p) => p,
        Err(err) => return (CheckStatus::Error, format!("{err:#}"), None),
    };

    // Start host-side state API Unix socket server for `shelter.internal`.
    let state_server = match EffectStateServer::start(&state.data_dir, &job.project_id, state_token)
    {
        Ok(s) => s,
        Err(err) => {
            return (
                CheckStatus::Error,
                format!("State API failed: {err:#}"),
                None,
            );
        }
    };

    // Start host-side ephemeral SSH agent with CA user cert + fallback SSH keys.
    let mut agent_builder = EphemeralSshAgentBuilder::new();
    let mut ca_key_id: Option<String> = None;
    if !settings.ssh_principals.is_empty() {
        match EphemeralSshAgentBuilder::generate_ephemeral_ed25519() {
            Ok((sk, pub_openssh)) => {
                let valid_secs = u64::try_from(settings.effect_timeout_secs)
                    .unwrap_or(600)
                    .saturating_add(60);
                match ssh_ca::sign_effect_user_cert(
                    state,
                    &job.project_id,
                    &project_row.path,
                    job.id,
                    &job.commit_id,
                    &pub_openssh,
                    &settings.ssh_principals,
                    valid_secs,
                )
                .await
                {
                    Ok(cert) => {
                        ca_key_id = Some(cert.key_id.clone());
                        agent_builder.add_certified_ed25519(sk, cert.certificate_blob, cert.key_id);
                    }
                    Err(err) => {
                        return (
                            CheckStatus::Error,
                            format!("Failed to sign SSH user certificate: {err:#}"),
                            None,
                        );
                    }
                }
            }
            Err(err) => {
                return (
                    CheckStatus::Error,
                    format!("Failed to generate ephemeral SSH key: {err:#}"),
                    None,
                );
            }
        }
    }
    for (sec_id, sec_name, key_pem) in &plan.fallback_ssh_keys {
        if let Err(err) =
            agent_builder.add_fallback_ssh_key(sec_id.clone(), sec_name.clone(), key_pem)
        {
            return (CheckStatus::Error, format!("{err:#}"), None);
        }
    }
    let agent = match agent_builder.start() {
        Ok(a) => a,
        Err(err) => {
            return (
                CheckStatus::Error,
                format!("Failed to start host SSH agent: {err:#}"),
                None,
            );
        }
    };

    // Record `file_mount` audit events for any File-kind secrets that enter the VM.
    for sec in &decrypted {
        if sec.kind == ProjectSecretKind::File {
            let _ = crate::server::secrets::record_audit_event(
                state,
                &job.project_id,
                Some(&sec.id),
                &sec.name,
                Some(job.id),
                "vm",
                0,
                "file_mount",
                1,
            )
            .await;
        }
    }

    let exec_res = run_effect_in_sandbox(
        state,
        &project_row,
        job,
        &settings,
        &plan,
        &state_server,
        &agent,
    )
    .await;

    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
    let sign_events = agent.sign_events();
    let mut secrets_used = BTreeSet::new();
    let mut hosts_used = BTreeSet::new();

    for ev in &sign_events {
        secrets_used.insert(ev.key_id.clone());
        let _ = crate::server::secrets::record_audit_event(
            state,
            &job.project_id,
            ev.secret_id.as_ref(),
            &ev.key_id,
            Some(job.id),
            "ssh-agent",
            22,
            "ssh_sign",
            1,
        )
        .await;
    }

    match exec_res {
        Ok((status, exit_code, log, cred_hits)) => {
            for (rule_id, hits) in cred_hits {
                if hits == 0 {
                    continue;
                }
                if let Some(rule) = plan.http_rules.iter().find(|r| r.rule_id == rule_id) {
                    secrets_used.insert(rule.secret_name.clone());
                    hosts_used.insert(rule.host.clone());
                    let _ = crate::server::secrets::record_audit_event(
                        state,
                        &job.project_id,
                        rule.secret_id.as_ref(),
                        &rule.secret_name,
                        Some(job.id),
                        &rule.host,
                        443,
                        rule.header.as_deref().unwrap_or("placeholder"),
                        hits,
                    )
                    .await;
                }
            }
            for s in &plan.enters_vm_secrets {
                secrets_used.insert(s.clone());
            }
            let summary = EffectResultSummary {
                exit_code,
                duration_ms,
                secrets_used: secrets_used.into_iter().collect(),
                hosts_used: hosts_used.into_iter().collect(),
                enters_vm_secrets: plan.enters_vm_secrets,
                ssh_sign_count: sign_events.len() as i64,
                ca_key_id,
            };
            let result_json = serde_json::to_string(&summary).ok();
            (status, log, result_json)
        }
        Err(err) => {
            let summary = EffectResultSummary {
                exit_code: None,
                duration_ms,
                secrets_used: secrets_used.into_iter().collect(),
                hosts_used: hosts_used.into_iter().collect(),
                enters_vm_secrets: plan.enters_vm_secrets,
                ssh_sign_count: sign_events.len() as i64,
                ca_key_id,
            };
            (
                CheckStatus::Error,
                format!("Effect sandbox error: {err:#}"),
                serde_json::to_string(&summary).ok(),
            )
        }
    }
}

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
async fn run_effect_in_sandbox(
    state: &AppState,
    project_row: &project::Model,
    job: &EffectJobRow,
    settings: &EffectiveDeploySettings,
    plan: &EffectSecretsPlan,
    state_server: &EffectStateServer,
    agent: &ssh_ca::EphemeralSshAgent,
) -> anyhow::Result<(CheckStatus, Option<i32>, String, Vec<(String, u64)>)> {
    use playpen::egress::{CredentialRule, EgressPolicy, HostPattern, Route, Secret};
    use playpen::{
        ExecOptions, Image, Mount, Network, Runtime, RuntimeConfig, SandboxSetup, SandboxSpec,
        SlotKind,
    };

    let Some(runner) = &state.ci else {
        anyhow::bail!("local Playpen runner is not configured");
    };
    let (vmm, image_dir) = runner.machine.effects_paths();

    let effects_state = state.data_dir.join("effects-runtime");
    std::fs::create_dir_all(&effects_state)?;
    let mut rt_cfg = RuntimeConfig::new(&effects_state);
    rt_cfg.vmm_binary = vmm.to_owned();
    rt_cfg.enable_ssh_agent = true;
    rt_cfg.fs_slots = vec![SlotKind::ReadOnly, SlotKind::ReadOnly, SlotKind::ReadOnly];
    let runtime = Runtime::new(rt_cfg).context("start Playpen effects runtime")?;

    let mut policy = EgressPolicy::default();
    for entry in &settings.allowed_deploy_hosts {
        let pat: HostPattern = entry
            .host
            .parse()
            .with_context(|| format!("parse deploy host pattern {:?}", entry.host))?;
        if entry.allow_private {
            policy.allow_private_hosts.push(pat);
        } else {
            policy.allow.push(pat);
        }
    }
    for rule in &plan.http_rules {
        if rule.host != "shelter.internal" {
            let pat: HostPattern = rule
                .host
                .parse()
                .with_context(|| format!("parse secret host pattern {:?}", rule.host))?;
            policy.allow.push(pat);
        }
        let pat: HostPattern = rule
            .host
            .parse()
            .with_context(|| format!("parse rule host pattern {:?}", rule.host))?;
        let mut cred =
            CredentialRule::replace(pat, &rule.placeholder, Secret::new(&rule.real_value))
                .with_id(&rule.rule_id);
        if let Some(hdr) = &rule.header {
            cred = cred.with_header(hdr);
        }
        if rule.allow_plain_http {
            cred = cred.with_plain_http(true);
        }
        policy.credentials.push(cred);
    }
    policy.routes.push(Route {
        host: "shelter.internal".parse().expect("valid internal host"),
        socket: state_server.socket_path().to_owned(),
    });
    let timeout_secs = u64::try_from(settings.effect_timeout_secs).unwrap_or(600);
    policy.idle_timeout = Some(Duration::from_secs(
        timeout_secs.max(300).saturating_add(60),
    ));

    let checkout = crate::server::ci::export_source(state, &job.project_id, &job.commit_id).await?;
    let closures_dir = effect_closure_dir(&state.data_dir, &job.project_id);
    std::fs::create_dir_all(&closures_dir)?;

    // Stage read-only effect metadata (`hercules-ci-secrets.json` and `known_hosts`) in a private
    // host temp directory mounted RO inside the guest at `/run/shelter-effect`.
    let meta_dir = tempfile::Builder::new()
        .prefix("shelter-effect-meta-")
        .tempdir()
        .context("create temp dir for effect metadata")?;
    std::fs::set_permissions(meta_dir.path(), std::fs::Permissions::from_mode(0o700))?;
    let secrets_host = meta_dir.path().join("hercules-ci-secrets.json");
    std::fs::write(&secrets_host, plan.secrets_json.as_bytes())?;
    std::fs::set_permissions(&secrets_host, std::fs::Permissions::from_mode(0o600))?;
    let known_hosts_host = meta_dir.path().join("known_hosts");
    std::fs::write(&known_hosts_host, settings.known_hosts.as_bytes())?;
    std::fs::set_permissions(&known_hosts_host, std::fs::Permissions::from_mode(0o644))?;

    let mut setup = SandboxSetup::default()
        .mount(Mount::ro(checkout.source(), "/source"))
        .mount(Mount::ro(&closures_dir, "/effect-closures"))
        .mount(Mount::ro(meta_dir.path(), "/run/shelter-effect"))
        .env("IN_HERCULES_CI_EFFECT", "true")
        .env("HERCULES_CI_PROJECT_ID", project_row.id.as_str())
        .env("HERCULES_CI_PROJECT_PATH", &project_row.path)
        .env("HERCULES_CI_API_BASE_URL", "http://shelter.internal")
        .env(
            "HERCULES_CI_SECRETS_JSON",
            "/run/shelter-effect/hercules-ci-secrets.json",
        )
        .env("SHELTER_KNOWN_HOSTS", "/run/shelter-effect/known_hosts")
        .env(
            "SHELTER_EFFECT_NAME",
            job.effect_name.as_deref().unwrap_or("default"),
        )
        .env("SHELTER_COMMIT_ID", &job.commit_id)
        .ssh_agent(agent.socket_path());
    setup.network = Network::Proxy(policy);

    let image = Image::open(image_dir).context("open Playpen effects image")?;
    let spec = SandboxSpec::new(image);
    let sandbox = runtime
        .create(spec, setup)
        .await
        .context("boot effects sandbox")?;

    let effect_name = job.effect_name.as_deref().unwrap_or("default");
    let script = format!(
        "set -euo pipefail\n\
         echo \"[shelter-effect] running effect '{effect_name}' at commit {}\"\n\
         if [ -x /effect-closures/run-effect ]; then\n\
           exec /effect-closures/run-effect\n\
         fi\n\
         echo \"[shelter-effect] no staged effect runner binary found in /effect-closures\"\n\
         exit 1\n",
        job.commit_id
    );
    let exec_opts = ExecOptions {
        cwd: Some("/source".to_owned()),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        sandbox
            .exec(["/bin/sh", "-c", &script], exec_opts)
            .await?
            .collect(16 << 20)
            .await
    })
    .await;
    let cred_hits: Vec<(String, u64)> = sandbox
        .egress_credential_hits()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let _ = sandbox.stop().await;

    match output {
        Ok(Ok(out)) => {
            let mut log = String::from_utf8_lossy(&out.stdout).into_owned();
            if !out.stderr.is_empty() {
                if !log.is_empty() && !log.ends_with('\n') {
                    log.push('\n');
                }
                log.push_str(&String::from_utf8_lossy(&out.stderr));
            }
            let status = if out.status.code == Some(0) {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            };
            Ok((status, out.status.code, log, cred_hits))
        }
        Err(_) => Ok((
            CheckStatus::TimedOut,
            None,
            format!("Effect timed out after {timeout_secs}s"),
            cred_hits,
        )),
        Ok(Err(err)) => Err(err.into()),
    }
}

#[cfg(not(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
async fn run_effect_in_sandbox(
    _state: &AppState,
    _project_row: &project::Model,
    _job: &EffectJobRow,
    _settings: &EffectiveDeploySettings,
    _plan: &EffectSecretsPlan,
    _state_server: &EffectStateServer,
    _agent: &ssh_ca::EphemeralSshAgent,
) -> anyhow::Result<(CheckStatus, Option<i32>, String, Vec<(String, u64)>)> {
    anyhow::bail!("Local effects execution requires x86_64 or aarch64 Linux")
}

// ---------------------------------------------------------------------------
// Queries & manual retry (RPC + REST)
// ---------------------------------------------------------------------------

pub(crate) async fn list_effects_for_project(
    db: &DatabaseConnection,
    project_id: &ProjectId,
    bookmark: Option<&str>,
    commit: Option<&str>,
    limit: u64,
) -> ApiResult<Vec<EffectRunView>> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        effect_name: Option<String>,
        bookmark: Option<String>,
        commit_id: String,
        status: String,
        no_supersede: i64,
        target_system: String,
        log: Option<String>,
        result_json: Option<String>,
    }
    let lim = i64::try_from(limit.clamp(1, 100)).unwrap_or(50);
    let rows = Row::find_by_statement(statement(
        "SELECT id, effect_name, bookmark, commit_id, status, no_supersede, target_system, log, result_json
         FROM sandbox_jobs
         WHERE project_id = ? AND kind = 'effect'
           AND (?2 IS NULL OR bookmark = ?2)
           AND (?3 IS NULL OR commit_id = ?3)
         ORDER BY id DESC LIMIT ?4",
        [
            project_id.as_str().into(),
            bookmark.into(),
            commit.into(),
            lim.into(),
        ],
    ))
    .all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| EffectRunView {
            id: r.id,
            effect_name: r.effect_name.unwrap_or_else(|| "effect".to_owned()),
            bookmark: r.bookmark,
            commit_id: r.commit_id,
            status: r.status,
            no_supersede: r.no_supersede != 0,
            target_system: r.target_system,
            log: r.log,
            result: r
                .result_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<EffectResultSummary>(j).ok()),
        })
        .collect())
}

/// Lists recent Hercules CI effect runs for a project (optionally filtered by bookmark or commit).
#[treat::rpc(browser)]
pub async fn project_effects(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    bookmark: Option<String>,
    commit: Option<String>,
    limit: Option<u64>,
) -> ApiResult<Vec<EffectRunView>> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let pid = crate::server::proposals::rows::project_id(&project);
    list_effects_for_project(
        &state.db,
        &pid,
        bookmark.as_deref(),
        commit.as_deref(),
        limit.unwrap_or(30),
    )
    .await
}

/// Manually retries a failed, timed-out, or errored effect job by queueing a fresh run (maintainers
/// only). Effects are never retried automatically.
#[treat::rpc(browser)]
pub async fn retry_project_effect(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<EffectRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let pid = crate::server::proposals::rows::project_id(&project);
    if !can_maintain(&state.db, &pid, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can retry effect runs",
        ));
    }
    #[derive(FromQueryResult)]
    struct Orig {
        commit_id: String,
        status: String,
        bookmark: Option<String>,
        effect_name: Option<String>,
        no_supersede: i64,
        target_system: String,
    }
    let orig = Orig::find_by_statement(statement(
        "SELECT commit_id, status, bookmark, effect_name, no_supersede, target_system
         FROM sandbox_jobs WHERE id = ? AND project_id = ? AND kind = 'effect'",
        [job_id.into(), pid.as_str().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("effect_not_found", "Effect job not found"))?;

    if !matches!(orig.status.as_str(), "failed" | "timed_out" | "error") {
        return Err(ApiError::conflict(
            "effect_not_retryable",
            format!("Cannot retry an effect in status '{}'", orig.status),
        ));
    }
    let effect_name = orig.effect_name.unwrap_or_else(|| "effect".to_owned());
    let retry_key = format!("retry:{job_id}:{}", now_millis());
    state
        .db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name, no_supersede)
             VALUES (?, 'effect', ?, ?, ?, ?, ?, ?)",
            [
                pid.as_str().into(),
                retry_key.as_str().into(),
                orig.commit_id.as_str().into(),
                orig.target_system.as_str().into(),
                orig.bookmark.as_deref().into(),
                effect_name.as_str().into(),
                orig.no_supersede.into(),
            ],
        ))
        .await?;
    state.runner_hub.notify_jobs();

    let new_id: i64 = state
        .db
        .query_one_raw(statement(
            "SELECT id FROM sandbox_jobs WHERE project_id = ? AND kind = 'effect' AND job_key = ?",
            [pid.as_str().into(), retry_key.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok())
        .unwrap_or(0);
    Ok(EffectRunView {
        id: new_id,
        effect_name,
        bookmark: orig.bookmark,
        commit_id: orig.commit_id,
        status: "queued".to_owned(),
        no_supersede: orig.no_supersede != 0,
        target_system: orig.target_system,
        log: None,
        result: None,
    })
}

/// Re-queues a previously passed effect job's commit on its bookmark as a manual rollback
/// (maintainers only).
#[treat::rpc(browser)]
pub async fn rollback_project_effect(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    job_id: i64,
) -> ApiResult<EffectRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let pid = crate::server::proposals::rows::project_id(&project);
    if !can_maintain(&state.db, &pid, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can trigger effect rollbacks",
        ));
    }
    #[derive(FromQueryResult)]
    struct Orig {
        commit_id: String,
        status: String,
        bookmark: Option<String>,
        effect_name: Option<String>,
        no_supersede: i64,
        target_system: String,
    }
    let orig = Orig::find_by_statement(statement(
        "SELECT commit_id, status, bookmark, effect_name, no_supersede, target_system
         FROM sandbox_jobs WHERE id = ? AND project_id = ? AND kind = 'effect'",
        [job_id.into(), pid.as_str().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| ApiError::not_found("effect_not_found", "Effect job not found"))?;

    if orig.status != "passed" {
        return Err(ApiError::conflict(
            "effect_not_rollbackable",
            format!(
                "Only previously passed effect runs can be rolled back to (status: '{}')",
                orig.status
            ),
        ));
    }
    let effect_name = orig.effect_name.unwrap_or_else(|| "effect".to_owned());
    let rollback_key = format!("rollback:{job_id}:{}", now_millis());
    state
        .db
        .execute_raw(statement(
            "INSERT INTO sandbox_jobs
                 (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name, no_supersede)
             VALUES (?, 'effect', ?, ?, ?, ?, ?, ?)",
            [
                pid.as_str().into(),
                rollback_key.as_str().into(),
                orig.commit_id.as_str().into(),
                orig.target_system.as_str().into(),
                orig.bookmark.as_deref().into(),
                effect_name.as_str().into(),
                orig.no_supersede.into(),
            ],
        ))
        .await?;
    state.runner_hub.notify_jobs();

    let new_id: i64 = state
        .db
        .query_one_raw(statement(
            "SELECT id FROM sandbox_jobs WHERE project_id = ? AND kind = 'effect' AND job_key = ?",
            [pid.as_str().into(), rollback_key.as_str().into()],
        ))
        .await?
        .and_then(|r| r.try_get_by_index(0).ok())
        .unwrap_or(0);
    Ok(EffectRunView {
        id: new_id,
        effect_name,
        bookmark: orig.bookmark,
        commit_id: orig.commit_id,
        status: "queued".to_owned(),
        no_supersede: orig.no_supersede != 0,
        target_system: orig.target_system,
        log: None,
        result: None,
    })
}

/// Keeps `DateTime<Utc>` in scope for generated schema docs if needed.
#[allow(dead_code)]
fn _now() -> DateTime<Utc> {
    Utc::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::SecretAvailability;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;

    #[test]
    fn secrets_plan_uses_placeholders_for_http_and_flags_file_secrets() {
        let http_sec = DecryptedSecret {
            id: ProjectSecretId::new(),
            name: "DEPLOY_API_TOKEN".into(),
            kind: ProjectSecretKind::HttpHeader,
            header_name: Some("authorization".into()),
            allowed_hosts: vec!["api.deploy.example".into()],
            availability: SecretAvailability::TrunkEffects,
            value: "super-real-api-secret".into(),
            dry_run_value: Some("dry-api-token".into()),
            version: 1,
        };
        let ssh_sec = DecryptedSecret {
            id: ProjectSecretId::new(),
            name: "FALLBACK_SSH".into(),
            kind: ProjectSecretKind::SshKey,
            header_name: None,
            allowed_hosts: vec![],
            availability: SecretAvailability::TrunkEffects,
            value: "-----BEGIN OPENSSH PRIVATE KEY-----\nsecret".into(),
            dry_run_value: None,
            version: 1,
        };
        let file_sec = DecryptedSecret {
            id: ProjectSecretId::new(),
            name: "AWS_CREDS".into(),
            kind: ProjectSecretKind::File,
            header_name: None,
            allowed_hosts: vec![],
            availability: SecretAvailability::TrunkEffects,
            value: r#"{"accessKeyId":"AKIA","secretAccessKey":"REAL"}"#.into(),
            dry_run_value: None,
            version: 1,
        };

        let plan =
            build_effect_secrets_plan(&[http_sec, ssh_sec, file_sec], "real-state-token", false)
                .unwrap();

        // Real HTTP secret, state API token, and SSH key MUST NOT appear in guest JSON.
        assert!(!plan.secrets_json.contains("super-real-api-secret"));
        assert!(!plan.secrets_json.contains("real-state-token"));
        assert!(!plan.secrets_json.contains("OPENSSH PRIVATE KEY"));
        assert!(plan.secrets_json.contains("shlsec_"));
        assert_eq!(plan.enters_vm_secrets, vec!["AWS_CREDS"]);
        assert_eq!(plan.fallback_ssh_keys.len(), 1);
        assert!(plan.http_rules.iter().any(|r| r.host == "shelter.internal"
            && r.real_value == "real-state-token"
            && r.allow_plain_http));
        assert!(
            plan.http_rules
                .iter()
                .any(|r| r.host == "api.deploy.example" && r.real_value == "super-real-api-secret")
        );
    }

    #[tokio::test]
    async fn state_api_enforces_bearer_token_and_persists_per_project() {
        let dir = tempfile::tempdir().unwrap();
        let pid = ProjectId::new();
        let server = EffectStateServer::start(dir.path(), &pid, "tok-123".into()).unwrap();

        async fn send_raw(sock: &Path, raw: &[u8]) -> String {
            let mut s = UnixStream::connect(sock).await.unwrap();
            s.write_all(raw).await.unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.unwrap();
            String::from_utf8_lossy(&resp).into_owned()
        }

        // Wrong token -> 401
        let r1 = send_raw(
            server.socket_path(),
            b"GET /api/v1/current-task/state/tfstate/data HTTP/1.1\r\nHost: shelter.internal\r\nAuthorization: Bearer wrong\r\n\r\n",
        )
        .await;
        assert!(r1.starts_with("HTTP/1.1 401"), "{r1}");

        // Path traversal -> 400
        let r2 = send_raw(
            server.socket_path(),
            b"GET /api/v1/current-task/state/../etc/data HTTP/1.1\r\nHost: shelter.internal\r\nAuthorization: Bearer tok-123\r\n\r\n",
        )
        .await;
        assert!(r2.starts_with("HTTP/1.1 400"), "{r2}");

        // PUT + GET roundtrip
        let put = send_raw(
            server.socket_path(),
            b"PUT /api/v1/current-task/state/deploy.state/data HTTP/1.1\r\nHost: shelter.internal\r\nAuthorization: Bearer tok-123\r\nContent-Length: 11\r\n\r\nhello-state",
        )
        .await;
        assert!(put.starts_with("HTTP/1.1 200"), "{put}");

        let get = send_raw(
            server.socket_path(),
            b"GET /api/v1/current-task/state/deploy.state/data HTTP/1.1\r\nHost: shelter.internal\r\nAuthorization: Bearer tok-123\r\n\r\n",
        )
        .await;
        assert!(get.starts_with("HTTP/1.1 200"), "{get}");
        assert!(get.ends_with("hello-state"), "{get}");
    }

    #[tokio::test]
    async fn push_effects_supersede_older_queued_unless_no_supersede_and_respect_deploy_bookmarks()
    {
        let f = ProjectFixture::new("alice/eff-queue").await;
        let project = f.project().await;
        let project_id = rows::project_id(&project);

        let outputs = vec![
            FlakeOutput {
                kind: "effects".into(),
                system: Some("x86_64-linux".into()),
                name: "deploy-web".into(),
                derivation: Some("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-deploy.drv".into()),
                fingerprint: Some(
                    r#"{"job":"default","is_effect":true,"no_supersede":false}"#.into(),
                ),
                error: None,
                cached_store_path: None,
                cached_nar_size: None,
                closure_size: None,
                closure_paths: None,
            },
            FlakeOutput {
                kind: "effects".into(),
                system: Some("x86_64-linux".into()),
                name: "publish-release".into(),
                derivation: Some("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-pub.drv".into()),
                fingerprint: Some(
                    r#"{"job":"default","is_effect":true,"no_supersede":true}"#.into(),
                ),
                error: None,
                cached_store_path: None,
                cached_nar_size: None,
                closure_size: None,
                closure_paths: None,
            },
        ];

        // Non-deploy bookmark (`feature`) queues nothing.
        let n0 = enqueue_effects_for_push(&f.state, &project_id, "feature", "c0", "0", &outputs)
            .await
            .unwrap();
        assert_eq!(n0, 0);

        // Push 1 on `main` queues both effects.
        let n1 = enqueue_effects_for_push(&f.state, &project_id, "main", "c1", "1", &outputs)
            .await
            .unwrap();
        assert_eq!(n1, 2);

        // Push 2 on `main` supersedes `deploy-web` from push 1, preserves `publish-release`
        // (`no_supersede = true`), and queues both for push 2.
        let n2 = enqueue_effects_for_push(&f.state, &project_id, "main", "c2", "2", &outputs)
            .await
            .unwrap();
        assert_eq!(n2, 2);

        let runs = list_effects_for_project(&f.state.db, &project_id, Some("main"), None, 10)
            .await
            .unwrap();
        assert_eq!(runs.len(), 4);
        let c1_web = runs
            .iter()
            .find(|r| r.commit_id == "c1" && r.effect_name == "deploy-web")
            .unwrap();
        assert_eq!(c1_web.status, "superseded");
        let c1_pub = runs
            .iter()
            .find(|r| r.commit_id == "c1" && r.effect_name == "publish-release")
            .unwrap();
        assert_eq!(c1_pub.status, "queued");
    }
}
