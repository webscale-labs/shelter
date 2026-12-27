//! Server-side HTTP dispatcher for remote `shelter-runner` daemons (`/api/v1/runner/*`).
//!
//! Responsibilities:
//! - Long-polling job dispatch (`POST /api/v1/runner/poll`) with strict project-scope, Nix
//!   `system`, and capability label matching.
//! - Deterministic commit checkout archive streaming (`GET /api/v1/runner/jobs/{id}/source`).
//! - Lease heartbeats and cancellation signaling (`POST /api/v1/runner/jobs/{id}/heartbeat`).
//! - Live log & build graph streaming into browser SSE (`/api/ci/events`)
//!   (`POST /api/v1/runner/jobs/{id}/progress`).
//! - Host-validated, host-signed NAR binary cache ingest for trunk builds only
//!   (`POST /api/v1/runner/jobs/{id}/artifacts`).
//! - Idempotent job completion (`POST /api/v1/runner/jobs/{id}/complete`).
//! - Background lease reaper (`spawn_lease_reaper`) that requeues crashed/silent runners up to
//!   `MAX_LEASE_ATTEMPTS` before marking the job `error`.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, EntityTrait as _, FromQueryResult};
use shelter_proto::runner::{
    ArtifactUploadResponse, ClaimedJob, CompleteRequest, CompleteResponse, DEFAULT_LEASE_TTL_SECS,
    DEFAULT_POLL_TIMEOUT_SECS, EffectCredentialRuleRef, EffectHostEntryRef, EffectJobConfig,
    ExtraFetchHostRef, FetchCredentialRuleRef, FetchCredentialsRef, HeartbeatRequest,
    HeartbeatResponse, JobLimits, LEASE_TOKEN_PREFIX, PinnedTreeRef, PollRequest, ProgressRequest,
    ProgressResponse, RUNNER_API_PREFIX, RunnerJobKind, RunnerJobStatus, SshCertRequest,
    SshCertResponse, normalize_labels, normalize_systems,
};
use tokio::sync::{Notify, watch};
use treat::axum::body::Body;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::server::ci::{self, CheckRun, CheckStatus, LiveRunState};
use crate::server::ci_automation::{self, Published};
use crate::server::ci_graph::{BuildGraph, BuildGraphHead};
use crate::server::ci_options::cache_project;
use crate::server::ci_report::CheckReportHead;
use crate::server::ci_runners::{self, RunnerRow};
use crate::server::nix_cache::Bundle;
use crate::server::query::statement;
use crate::server::storage::{ProjectId as StorageProjectId, now_millis};
use crate::server::typeid::ProjectId;

/// Maximum JSON request body size for poll/heartbeat/progress/complete (4 MiB).
const MAX_JSON_BODY: usize = 4 << 20;

/// Maximum raw NAR tar bundle size accepted by `/artifacts` (2 GiB, matching `playpen-nix`).
const MAX_ARTIFACT_BYTES: u64 = 2 << 30;

/// Maximum times a job may be claimed after lease timeouts before failing with `error`.
const MAX_LEASE_ATTEMPTS: i64 = 2;

/// Interval at which the lease reaper scans for expired running leases.
const LEASE_REAP_INTERVAL: Duration = Duration::from_secs(15);

/// In-memory coordination hub shared across `AppState`:
/// - Wakes long-polling runners immediately when jobs are enqueued or re-queued.
/// - Bridges remote `/progress` updates into browser SSE `/api/ci/events`.
/// - Tracks published NAR metadata between `/artifacts` and `/complete` for trunk jobs.
#[derive(Clone, Default)]
pub struct CiRunnerHub {
    job_notify: Arc<Notify>,
    live_checks: Arc<Mutex<HashMap<(String, String), watch::Sender<Arc<LiveRunState>>>>>,
    published_artifacts: Arc<Mutex<HashMap<i64, Vec<Published>>>>,
}

impl CiRunnerHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wakes all long-polling runners so newly queued or re-queued jobs are claimed immediately.
    pub fn notify_jobs(&self) {
        self.job_notify.notify_waiters();
    }

    /// Subscribes to live updates of a remote proposal check, if one is currently running.
    pub(crate) fn subscribe_live(
        &self,
        proposal_id: &str,
        commit_id: &str,
    ) -> Option<watch::Receiver<Arc<LiveRunState>>> {
        self.live_checks
            .lock()
            .get(&(proposal_id.to_owned(), commit_id.to_owned()))
            .map(watch::Sender::subscribe)
    }

    fn start_live(&self, proposal_id: &str, commit_id: &str) {
        let (tx, _rx) = watch::channel(Arc::new(LiveRunState {
            run: CheckRun::running(String::new()),
            graph: None,
        }));
        self.live_checks
            .lock()
            .insert((proposal_id.to_owned(), commit_id.to_owned()), tx);
    }

    fn push_live(
        &self,
        proposal_id: &str,
        commit_id: &str,
        update: impl FnOnce(&LiveRunState) -> LiveRunState,
    ) {
        let map = self.live_checks.lock();
        if let Some(tx) = map.get(&(proposal_id.to_owned(), commit_id.to_owned())) {
            let current = tx.borrow().clone();
            let next = update(&current);
            tx.send_replace(Arc::new(next));
        }
    }

    fn finish_live(
        &self,
        proposal_id: &str,
        commit_id: &str,
        run: CheckRun,
        graph: Option<BuildGraph>,
    ) {
        if let Some(tx) = self
            .live_checks
            .lock()
            .remove(&(proposal_id.to_owned(), commit_id.to_owned()))
        {
            tx.send_replace(Arc::new(LiveRunState { run, graph }));
        }
    }

    fn record_uploaded_artifacts(&self, job_id: i64, entries: Vec<Published>) {
        self.published_artifacts
            .lock()
            .entry(job_id)
            .or_default()
            .extend(entries);
    }

    fn take_uploaded_artifacts(&self, job_id: i64) -> Vec<Published> {
        self.published_artifacts
            .lock()
            .remove(&job_id)
            .unwrap_or_default()
    }
}

fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let body = serde_json::json!({
        "error": code,
        "message": message.into(),
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn json_ok<T: serde::Serialize>(value: &T) -> Response {
    match serde_json::to_string(value) {
        Ok(body) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(err) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "encode_error",
            err.to_string(),
        ),
    }
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

async fn read_json_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = treat::axum::body::to_bytes(body, MAX_JSON_BODY)
        .await
        .map_err(|_| {
            json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "body_too_large",
                "Request body exceeds limit",
            )
        })?;
    serde_json::from_slice(&bytes).map_err(|err| {
        json_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            format!("Invalid JSON payload: {err}"),
        )
    })
}

fn parse_job_id(raw: &str) -> Result<i64, Response> {
    raw.parse::<i64>()
        .map_err(|_| json_error(StatusCode::BAD_REQUEST, "bad_job_id", "Invalid job ID"))
}

#[derive(Clone, Debug, FromQueryResult)]
struct LeasedJobRow {
    id: i64,
    project_id: ProjectId,
    kind: String,
    commit_id: String,
    before_commit: Option<String>,
    proposal_id: Option<String>,
    proposal_number: Option<i32>,
    status: String,
    target_system: String,
    required_labels: String,
    runner_id: Option<String>,
    lease_token_hash: Option<String>,
    attempt: i64,
    bookmark: Option<String>,
    effect_name: Option<String>,
}

async fn authenticate_lease(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
    allow_completed: bool,
) -> Result<LeasedJobRow, Response> {
    let job_id = parse_job_id(raw_job_id)?;
    let Some(token) = bearer_token(headers) else {
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "missing_token",
            "Missing Authorization: Bearer <lease_token>",
        ));
    };
    if !token.starts_with(LEASE_TOKEN_PREFIX) {
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "Expected a job lease bearer token",
        ));
    }
    let digest = ci_runners::hash_token(token);
    let row = LeasedJobRow::find_by_statement(statement(
        "SELECT id, project_id, kind, commit_id, before_commit, proposal_id, proposal_number,
                status, target_system, required_labels, runner_id, lease_token_hash, attempt,
                bookmark, effect_name
         FROM sandbox_jobs WHERE id = ?",
        [job_id.into()],
    ))
    .one(db)
    .await
    .map_err(|err| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            err.to_string(),
        )
    })?;

    let Some(row) = row else {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "job_not_found",
            "Job does not exist",
        ));
    };
    if row.lease_token_hash.as_deref() != Some(digest.as_str()) {
        return Err(json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_lease",
            "Lease token is invalid or has expired",
        ));
    }
    if !allow_completed && row.status != "running" {
        return Err(json_error(
            StatusCode::CONFLICT,
            "lease_inactive",
            format!("Job lease is no longer active (status: {})", row.status),
        ));
    }
    Ok(row)
}

async fn runner_still_active(db: &DatabaseConnection, runner_id: Option<&str>) -> bool {
    let Some(id) = runner_id else {
        return false;
    };
    db.query_one_raw(statement(
        "SELECT 1 FROM ci_runners WHERE id = ? AND enabled = 1",
        [id.into()],
    ))
    .await
    .ok()
    .flatten()
    .is_some()
}

/// `POST /api/v1/runner/poll`
pub async fn handle_poll(state: &AppState, headers: HeaderMap, body: Body) -> Response {
    let Some(raw_token) = bearer_token(&headers) else {
        return json_error(
            StatusCode::UNAUTHORIZED,
            "missing_token",
            "Missing Authorization: Bearer <runner_token>",
        );
    };
    let runner = match ci_runners::find_by_token(&state.db, raw_token).await {
        Ok(Some(r)) => r,
        Ok(None) => {
            return json_error(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "Unknown or revoked runner token",
            );
        }
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                err.to_string(),
            );
        }
    };
    let req: PollRequest = match read_json_body(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let reported_systems = match normalize_systems(&req.systems) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => runner.parsed_systems(),
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, "bad_system", msg),
    };
    // Validate any labels sent by the runner for wire sanity, but NEVER let a runner overwrite
    // server-assigned `ci_runners.labels` (prevents untrusted runners from self-asserting labels
    // to claim restricted jobs).
    if let Err(msg) = normalize_labels(&req.labels) {
        return json_error(StatusCode::BAD_REQUEST, "bad_label", msg);
    }
    let effective_labels = runner.parsed_labels();
    let max_jobs = i64::from(req.max_jobs.clamp(1, 64));
    let active_jobs = i64::from(req.active_jobs);
    let now = now_millis();

    if let Err(err) = state
        .db
        .execute_raw(statement(
            "UPDATE ci_runners
             SET last_seen_at = ?, active_jobs = ?, concurrency = ?,
                 systems = ?,
                 image_id = COALESCE(?, image_id),
                 version = COALESCE(?, version)
             WHERE id = ?",
            [
                now.into(),
                active_jobs.into(),
                max_jobs.into(),
                serde_json::to_string(&reported_systems)
                    .unwrap_or_else(|_| "[]".into())
                    .into(),
                req.image_id.clone().into(),
                req.version.clone().into(),
                runner.id.as_str().into(),
            ],
        ))
        .await
    {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            err.to_string(),
        );
    }

    if runner.enabled == 0 || req.active_jobs >= req.max_jobs.max(1) {
        return StatusCode::NO_CONTENT.into_response();
    }

    let wait_secs = req
        .wait_secs
        .unwrap_or(DEFAULT_POLL_TIMEOUT_SECS)
        .min(DEFAULT_POLL_TIMEOUT_SECS);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);

    loop {
        // Register notification BEFORE checking DB to avoid missed wakeups.
        let notified = state.runner_hub.job_notify.notified();
        match try_claim_job(state, &runner, &reported_systems, &effective_labels).await {
            Ok(Some(claimed)) => return json_ok(&claimed),
            Ok(None) => {}
            Err(err) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "claim_error",
                    err.to_string(),
                );
            }
        }
        let now_inst = tokio::time::Instant::now();
        if now_inst >= deadline {
            return StatusCode::NO_CONTENT.into_response();
        }
        let remaining = deadline - now_inst;
        let _ = tokio::time::timeout(remaining, notified).await;
    }
}

async fn try_claim_job(
    state: &AppState,
    runner: &RunnerRow,
    systems: &[String],
    labels: &[String],
) -> anyhow::Result<Option<ClaimedJob>> {
    // Load up to 64 queued candidates in priority order (trunk/proposal, then evaluations for page
    // visits, then those of proposal tips).
    let candidates = LeasedJobRow::find_by_statement(statement(
        "SELECT id, project_id, kind, commit_id, before_commit, proposal_id, proposal_number,
                status, target_system, required_labels, runner_id, lease_token_hash, attempt,
                bookmark, effect_name
         FROM sandbox_jobs
         WHERE status = 'queued'
           AND (?1 IS NULL OR project_id = ?1)
         ORDER BY CASE WHEN kind IN ('trunk', 'proposal') THEN 0
                       WHEN kind = 'effect' THEN 1
                       WHEN kind = 'scratch' THEN 2
                       WHEN kind = 'eval' AND proposal_number IS NULL THEN 3
                       WHEN kind = 'eval' THEN 4
                       ELSE 5 END, id ASC
         LIMIT 64",
        [runner.scope_project_id.clone().into()],
    ))
    .all(&state.db)
    .await?;

    for job in candidates {
        if job.kind == "effect" {
            if runner.trusted_for_effects == 0 {
                continue;
            }
            // Serialize effects per `(project_id, bookmark)`: never start a second effect while
            // another effect is already running on the same bookmark.
            if let Some(bm) = job.bookmark.as_deref() {
                let busy = state
                    .db
                    .query_one_raw(statement(
                        "SELECT 1 FROM sandbox_jobs
                         WHERE project_id = ? AND kind = 'effect' AND bookmark = ? AND status = 'running'
                         LIMIT 1",
                        [job.project_id.as_str().into(), bm.into()],
                    ))
                    .await?
                    .is_some();
                if busy {
                    continue;
                }
            }
        }
        if !systems.iter().any(|s| s == &job.target_system) {
            continue;
        }
        let required: Vec<String> = serde_json::from_str(&job.required_labels).unwrap_or_default();
        if !required
            .iter()
            .all(|req| labels.iter().any(|have| have == req))
        {
            continue;
        }

        // Projects with private source-fetch credentials may only dispatch to project-scoped or
        // server-trusted runners so credentials never go to untrusted shared runners.
        let project_fetch_creds =
            crate::server::secrets::fetch_credentials_for_project(state, &job.project_id)
                .await
                .unwrap_or(None);
        if project_fetch_creds.is_some()
            && runner.trusted_for_effects == 0
            && runner.scope_project_id.as_deref() != Some(job.project_id.as_str())
        {
            continue;
        }

        let lease_token = ci_runners::mint_lease_token()?;
        let lease_hash = ci_runners::hash_token(&lease_token);
        let now = now_millis();
        let expires_at = now + (DEFAULT_LEASE_TTL_SECS as i64) * 1000;

        let res = state
            .db
            .execute_raw(statement(
                "UPDATE sandbox_jobs
                 SET status = 'running',
                     runner_id = ?,
                     lease_token_hash = ?,
                     lease_expires_at = ?,
                     attempt = attempt + 1
                 WHERE id = ? AND status = 'queued'",
                [
                    runner.id.as_str().into(),
                    lease_hash.into(),
                    expires_at.into(),
                    job.id.into(),
                ],
            ))
            .await?;
        if res.rows_affected() == 0 {
            // Another runner claimed it concurrently; try the next candidate.
            continue;
        }

        // Resolve project path for runner diagnostics & cache namespace.
        let project_path: String = state
            .db
            .query_one_raw(statement(
                "SELECT path FROM projects WHERE id = ?",
                [job.project_id.as_str().into()],
            ))
            .await?
            .and_then(|row| row.try_get_by_index::<String>(0).ok())
            .unwrap_or_else(|| job.project_id.as_str().to_owned());

        let kind = match job.kind.as_str() {
            "trunk" => RunnerJobKind::Trunk,
            "proposal" => RunnerJobKind::ProposalCheck,
            "effect" => RunnerJobKind::Effect,
            _ => RunnerJobKind::Eval,
        };

        if let Some(proposal_id) = job.proposal_id.as_deref() {
            let base = job.before_commit.as_deref();
            state
                .db
                .execute_raw(statement(
                    "INSERT INTO proposal_ci_runs
                         (proposal_id, commit_id, base_commit_id, status, log, elapsed_ms, report, build_graph, target_system, runner_id)
                     VALUES (?, ?, ?, 'running', '', NULL, NULL, NULL, ?, ?)
                     ON CONFLICT (proposal_id, commit_id) DO UPDATE SET
                         status = 'running',
                         log = '',
                         elapsed_ms = NULL,
                         report = NULL,
                         build_graph = NULL,
                         base_commit_id = excluded.base_commit_id,
                         target_system = excluded.target_system,
                         runner_id = excluded.runner_id",
                    [
                        proposal_id.into(),
                        job.commit_id.as_str().into(),
                        base.into(),
                        job.target_system.as_str().into(),
                        runner.id.as_str().into(),
                    ],
                ))
                .await?;
            state.runner_hub.start_live(proposal_id, &job.commit_id);
        }

        let storage_pid = StorageProjectId::new(*job.project_id.uuid().as_bytes());
        let allow_cache_publish = kind == RunnerJobKind::Trunk;
        let read_write_build_cache = kind == RunnerJobKind::Trunk;
        let pinned_trees: Vec<PinnedTreeRef> =
            crate::server::ci_shelter_pins::extract_shelter_pins_from_commit(
                state,
                &job.project_id,
                &job.commit_id,
            )
            .await
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(idx, pin)| PinnedTreeRef {
                url: format!("{RUNNER_API_PREFIX}/jobs/{}/trees/{idx}", job.id),
                nar_hash: pin.nar_hash,
            })
            .collect();

        let extra_fetch_hosts: Vec<ExtraFetchHostRef> =
            crate::server::fetch_hosts::list_for_project(&state.db, &job.project_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|h| ExtraFetchHostRef {
                    host: h.host,
                    allow_private: h.allow_private,
                })
                .collect();
        let fetch_credentials: Option<FetchCredentialsRef> =
            project_fetch_creds.map(|creds| FetchCredentialsRef {
                cache_scope: Some(creds.cache_scope),
                rules: creds
                    .rules
                    .into_iter()
                    .enumerate()
                    .map(|(idx, r)| FetchCredentialRuleRef {
                        rule_id: format!("{}:{idx}", r.secret_id.as_str()),
                        host: r.host,
                        header: r.header,
                        value: r.value,
                    })
                    .collect(),
            });

        let effect = if kind == RunnerJobKind::Effect {
            if let Ok(Some(proj_model)) =
                crate::server::entities::project::Entity::find_by_id(job.project_id.clone())
                    .one(&state.db)
                    .await
            {
                let settings =
                    crate::server::ssh_ca::effective_deploy_settings(&state.db, &proj_model)
                        .await
                        .unwrap_or_else(|_| crate::server::ssh_ca::EffectiveDeploySettings {
                            deploy_bookmarks: vec![proj_model.default_bookmark.clone()],
                            ssh_principals: Vec::new(),
                            known_hosts: String::new(),
                            allowed_deploy_hosts: Vec::new(),
                            effect_timeout_secs: 600,
                            dry_run_ssh_enabled: false,
                            dry_run_ssh_principals: Vec::new(),
                        });
                let decrypted =
                    crate::server::secrets::decrypt_for_job(state, &job.project_id, false)
                        .await
                        .unwrap_or_default();
                let plan = crate::server::ci_effects::build_effect_secrets_plan(
                    &decrypted,
                    &lease_token,
                    false,
                )
                .ok();
                let (secrets_json, enters_vm_secrets, http_rules) = match plan {
                    Some(p) => (
                        p.secrets_json,
                        p.enters_vm_secrets,
                        p.http_rules
                            .into_iter()
                            .filter(|r| r.host != "shelter.internal")
                            .map(|r| EffectCredentialRuleRef {
                                rule_id: r.rule_id,
                                secret_name: r.secret_name,
                                host: r.host,
                                header: r.header,
                                placeholder: r.placeholder,
                                real_value: r.real_value,
                                allow_plain_http: r.allow_plain_http,
                            })
                            .collect(),
                    ),
                    None => ("{}".to_owned(), Vec::new(), Vec::new()),
                };
                Some(EffectJobConfig {
                    effect_name: job
                        .effect_name
                        .clone()
                        .unwrap_or_else(|| "default".to_owned()),
                    bookmark: job.bookmark.clone(),
                    timeout_secs: u64::try_from(settings.effect_timeout_secs.max(60))
                        .unwrap_or(600),
                    allowed_deploy_hosts: settings
                        .allowed_deploy_hosts
                        .into_iter()
                        .map(|h| EffectHostEntryRef {
                            host: h.host,
                            allow_private: h.allow_private,
                        })
                        .collect(),
                    known_hosts: settings.known_hosts,
                    secrets_json,
                    enters_vm_secrets,
                    http_rules,
                    ssh_enabled: !settings.ssh_principals.is_empty(),
                })
            } else {
                None
            }
        } else {
            None
        };

        return Ok(Some(ClaimedJob {
            job_id: job.id.to_string(),
            kind,
            project_path,
            project_cache_key: cache_project(storage_pid),
            commit_id: job.commit_id,
            before_commit: job.before_commit,
            proposal_number: job.proposal_number,
            target_system: job.target_system,
            lease_token,
            lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
            source_url: format!("{RUNNER_API_PREFIX}/jobs/{}/source", job.id),
            pinned_trees,
            extra_fetch_hosts,
            fetch_credentials,
            effect,
            packages_to_build: Vec::new(),
            allow_cache_publish,
            read_write_build_cache,
            limits: JobLimits::default(),
        }));
    }

    Ok(None)
}

/// `GET /api/v1/runner/jobs/{id}/source`
pub async fn handle_source(state: &AppState, headers: HeaderMap, job_id: &str) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    let Some(commit_id) = CommitId::try_from_hex(&job.commit_id) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "bad_commit",
            "Job commit ID is malformed",
        );
    };
    let storage_pid = StorageProjectId::new(*job.project_id.uuid().as_bytes());
    let snapshot = match state.registry.snapshot_by_id(storage_pid).await {
        Ok(s) => s,
        Err(err) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "project_missing",
                format!("Could not open project: {err}"),
            );
        }
    };
    let archive = match snapshot.archive(&commit_id, "source").await {
        Ok(a) => a,
        Err(err) => return json_error(err.status, err.code, err.message),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/gzip")],
        archive.bytes,
    )
        .into_response()
}

/// `GET /api/v1/runner/jobs/{id}/trees/{idx}`
pub async fn handle_pinned_tree(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    raw_idx: &str,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    let Ok(idx) = raw_idx.parse::<usize>() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "bad_tree_index",
            "Invalid pinned tree index",
        );
    };
    let pins = match crate::server::ci_shelter_pins::extract_shelter_pins_from_commit(
        state,
        &job.project_id,
        &job.commit_id,
    )
    .await
    {
        Ok(pins) => pins,
        Err(err) => {
            return json_error(StatusCode::BAD_REQUEST, "invalid_pins", format!("{err:#}"));
        }
    };
    let Some(pin) = pins.get(idx) else {
        return json_error(
            StatusCode::NOT_FOUND,
            "tree_not_found",
            "Pinned tree index out of range",
        );
    };
    let resolved = match crate::server::ci_shelter_pins::resolve_shelter_pins(
        state,
        &job.project_id,
        std::slice::from_ref(pin),
    )
    .await
    {
        Ok(mut r) if !r.is_empty() => r.remove(0),
        Ok(_) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "tree_not_found",
                "Pinned tree could not be resolved",
            );
        }
        Err(err) => {
            return json_error(StatusCode::FORBIDDEN, "input_denied", format!("{err:#}"));
        }
    };
    let Some(commit_id) = CommitId::try_from_hex(&resolved.rev) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "bad_commit",
            "Pinned tree commit ID is malformed",
        );
    };
    let storage_pid = StorageProjectId::new(*resolved.target_project_id.uuid().as_bytes());
    let snapshot = match state.registry.snapshot_by_id(storage_pid).await {
        Ok(s) => s,
        Err(_) => {
            return json_error(
                StatusCode::FORBIDDEN,
                "input_denied",
                crate::server::ci_shelter_pins::PRIVATE_INPUT_DENIED,
            );
        }
    };
    let archive = match snapshot.archive(&commit_id, "tree").await {
        Ok(a) => a,
        Err(err) => return json_error(err.status, err.code, err.message),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/gzip")],
        archive.bytes,
    )
        .into_response()
}

/// `POST /api/v1/runner/jobs/{id}/heartbeat`
pub async fn handle_heartbeat(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    let req: HeartbeatRequest = match read_json_body(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let active = runner_still_active(&state.db, job.runner_id.as_deref()).await;
    let now = now_millis();
    let expires_at = now + (DEFAULT_LEASE_TTL_SECS as i64) * 1000;
    if active {
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE sandbox_jobs SET lease_expires_at = ? WHERE id = ? AND status = 'running'",
                [expires_at.into(), job.id.into()],
            ))
            .await;
    }
    if let Some(runner_id) = job.runner_id.as_deref() {
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE ci_runners
                 SET last_seen_at = ?, active_jobs = ?, image_id = COALESCE(?, image_id)
                 WHERE id = ?",
                [
                    now.into(),
                    i64::from(req.active_jobs).into(),
                    req.image_id.into(),
                    runner_id.into(),
                ],
            ))
            .await;
    }
    json_ok(&HeartbeatResponse {
        cancelled: !active,
        lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
    })
}

/// `POST /api/v1/runner/jobs/{id}/progress`
pub async fn handle_progress(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    let req: ProgressRequest = match read_json_body(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let active = runner_still_active(&state.db, job.runner_id.as_deref()).await;
    let now = now_millis();
    let expires_at = now + (DEFAULT_LEASE_TTL_SECS as i64) * 1000;
    let _ = state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs SET lease_expires_at = ? WHERE id = ? AND status = 'running'",
            [expires_at.into(), job.id.into()],
        ))
        .await;

    let parsed_graph = req
        .graph_json
        .as_deref()
        .and_then(|json| BuildGraph::parse(json).ok());
    let graph_head = req.graph_json.as_deref().and_then(BuildGraphHead::of);

    if let Some(proposal_id) = job.proposal_id.as_deref() {
        state
            .runner_hub
            .push_live(proposal_id, &job.commit_id, |prev| {
                let mut log = match (&req.log_reset, &req.log_chunk) {
                    (Some(reset), _) => reset.clone(),
                    (None, Some(chunk)) => {
                        let mut next = prev.run.log.clone();
                        next.push_str(chunk);
                        next
                    }
                    (None, None) => prev.run.log.clone(),
                };
                if log.len() > ci::MAX_LOG_BYTES {
                    ci::prefix_tail(&mut log, ci::TRUNCATED);
                }
                let next_graph = parsed_graph.clone().or_else(|| prev.graph.clone());
                let next_head = graph_head.clone().or_else(|| prev.run.graph.clone());
                LiveRunState {
                    run: CheckRun {
                        status: CheckStatus::Running,
                        log,
                        elapsed_ms: None,
                        report: None,
                        graph: next_head,
                        target_system: Some(job.target_system.clone()),
                        runner_name: prev.run.runner_name.clone(),
                        job_id: Some(job.id),
                    },
                    graph: next_graph,
                }
            });
    }

    json_ok(&ProgressResponse { cancelled: !active })
}

/// `POST /api/v1/runner/jobs/{id}/artifacts`
pub async fn handle_artifacts(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    if job.kind != "trunk" {
        return json_error(
            StatusCode::FORBIDDEN,
            "artifacts_forbidden",
            "Only trunk jobs may publish artifacts to the project binary cache",
        );
    }

    let mut file = match tempfile::tempfile() {
        Ok(f) => f,
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "temp_error",
                err.to_string(),
            );
        }
    };
    let mut written: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(c) => c,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "stream_error",
                    format!("Failed to read artifact upload: {err}"),
                );
            }
        };
        written = written.saturating_add(chunk.len() as u64);
        if written > MAX_ARTIFACT_BYTES {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "artifact_too_large",
                "NAR export bundle exceeds maximum allowed size",
            );
        }
        if let Err(err) = file.write_all(&chunk) {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "io_error",
                err.to_string(),
            );
        }
    }

    // Host-side strict validation of every NAR hash, size, store path, and reference.
    let bundle = match tokio::task::spawn_blocking(move || Bundle::open(file)).await {
        Ok(Ok(b)) => Arc::new(b),
        Ok(Err(err)) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_bundle",
                format!("NAR export bundle rejected: {err:#}"),
            );
        }
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "join_error",
                err.to_string(),
            );
        }
    };

    let storage_pid = StorageProjectId::new(*job.project_id.uuid().as_bytes());
    let project = match state.registry.snapshot_by_id(storage_pid).await {
        Ok(snap) => snap.project().clone(),
        Err(err) => {
            return json_error(
                StatusCode::NOT_FOUND,
                "project_missing",
                format!("Could not open project: {err}"),
            );
        }
    };

    let total = bundle.len() as u64;
    let (log, published) = ci_automation::publish_bundle(&state.nix_cache, &project, bundle).await;
    let count = published.len() as u64;
    state
        .runner_hub
        .record_uploaded_artifacts(job.id, published);

    json_ok(&ArtifactUploadResponse {
        published: count,
        total,
        log,
    })
}

/// `POST /api/v1/runner/jobs/{id}/complete`
pub async fn handle_complete(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, true).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    if job.status != "running" {
        // Idempotent retry of an already completed lease.
        return json_ok(&CompleteResponse { accepted: true });
    }
    let req: CompleteRequest = match read_json_body(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let mut status = match req.status {
        RunnerJobStatus::Passed => CheckStatus::Passed,
        RunnerJobStatus::Failed => CheckStatus::Failed,
        RunnerJobStatus::TimedOut => CheckStatus::TimedOut,
        RunnerJobStatus::Error => CheckStatus::Error,
    };
    let mut log = req.log_tail;

    // Validate optional build graph JSON.
    let valid_graph_json = req
        .graph_json
        .as_deref()
        .and_then(|json| BuildGraph::parse(json).ok().map(|_| json.to_owned()));

    // Validate optional manifest JSON using the exact same bounds as local Playpen runs.
    let mut stored_manifest_json: Option<String> = None;
    let mut stored_changes_json: Option<String> = None;
    let mut parsed_manifest = None;

    if let Some(raw_manifest) = req.manifest_json.as_deref() {
        match ci_automation::parse_manifest(raw_manifest.as_bytes()) {
            Ok(manifest) => {
                if let Some(before_commit) = job.before_commit.as_deref()
                    && let Ok(Some(prev_json)) = ci_automation::saved_manifest_for_commit(
                        &state.db,
                        job.project_id.as_str(),
                        before_commit,
                    )
                    .await
                    && let Ok(before) = ci_automation::decode_stored_manifest(&prev_json)
                {
                    let diff = ci_automation::compare(&before, &manifest);
                    stored_changes_json = serde_json::to_string(&diff).ok();
                } else if job.kind == "trunk" && job.before_commit.is_none() {
                    let empty = ci_automation::Manifest::default();
                    let diff = ci_automation::compare(&empty, &manifest);
                    stored_changes_json = serde_json::to_string(&diff).ok();
                }
                stored_manifest_json = serde_json::to_string(&manifest).ok();
                parsed_manifest = Some(manifest);
            }
            Err(err) => {
                status = CheckStatus::Error;
                if !log.is_empty() && !log.ends_with('\n') {
                    log.push('\n');
                }
                log.push_str(&format!("Remote runner manifest rejected: {err:#}"));
            }
        }
    }

    // Record trunk build outputs & runtime closure snapshots for any uploaded NARs.
    let uploaded = state.runner_hub.take_uploaded_artifacts(job.id);
    if job.kind == "trunk"
        && status == CheckStatus::Passed
        && !uploaded.is_empty()
        && let Some(manifest) = parsed_manifest.as_ref()
    {
        let storage_pid = StorageProjectId::new(*job.project_id.uuid().as_bytes());
        if let Ok(snap) = state.registry.snapshot_by_id(storage_pid).await {
            if let Err(err) = ci_automation::record_published(
                state,
                snap.project(),
                &job.commit_id,
                manifest,
                &uploaded,
            )
            .await
            {
                if !log.is_empty() && !log.ends_with('\n') {
                    log.push('\n');
                }
                log.push_str(&format!(
                    "Nix binary cache: could not record the build's outputs: {err:#}"
                ));
            }
        }
    }

    if log.len() > ci::MAX_LOG_BYTES {
        ci::prefix_tail(&mut log, ci::TRUNCATED);
    }

    let status_val = sea_orm::ActiveEnum::to_value(&status);
    let image = stored_manifest_json
        .is_some()
        .then(|| req.image_id.clone())
        .flatten();

    let valid_result_json = if job.kind == "effect" {
        req.result_json
            .as_deref()
            .filter(|raw| raw.len() <= 64 * 1024)
            .and_then(|raw| {
                serde_json::from_str::<crate::server::ci_effects::EffectResultSummary>(raw)
                    .ok()
                    .and_then(|summary| serde_json::to_string(&summary).ok())
            })
    } else {
        None
    };

    if let Err(err) = state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs
             SET status = ?,
                 manifest = ?,
                 changes = ?,
                 log = ?,
                 image_id = ?,
                 build_graph = ?,
                 eval_stats = ?,
                 result_json = COALESCE(?, result_json),
                 lease_expires_at = NULL
             WHERE id = ? AND status = 'running'",
            [
                status_val.clone().into(),
                stored_manifest_json.into(),
                stored_changes_json.into(),
                log.as_str().into(),
                image.into(),
                valid_graph_json.as_deref().into(),
                parsed_manifest
                    .as_ref()
                    .and_then(ci_automation::Manifest::stats_json)
                    .into(),
                valid_result_json.as_deref().into(),
                job.id.into(),
            ],
        ))
        .await
    {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "db_error",
            err.to_string(),
        );
    }

    if let Some(proposal_id) = job.proposal_id.as_deref() {
        let elapsed_ms = req
            .elapsed_ms
            .and_then(|ms| i32::try_from(ms.clamp(0, i64::from(i32::MAX))).ok());
        let valid_report = req
            .report_json
            .as_deref()
            .filter(|json| CheckReportHead::of(json).is_some())
            .map(str::to_owned);
        let _ = state
            .db
            .execute_raw(statement(
                "UPDATE proposal_ci_runs
                 SET status = ?, log = ?, elapsed_ms = ?, report = ?, build_graph = ?
                 WHERE proposal_id = ? AND commit_id = ?",
                [
                    status_val.into(),
                    log.as_str().into(),
                    elapsed_ms.into(),
                    valid_report.as_deref().into(),
                    valid_graph_json.as_deref().into(),
                    proposal_id.into(),
                    job.commit_id.as_str().into(),
                ],
            ))
            .await;

        let parsed_graph = valid_graph_json
            .as_deref()
            .and_then(|json| BuildGraph::parse(json).ok());
        let final_run = CheckRun {
            status,
            log,
            elapsed_ms,
            report: valid_report.as_deref().and_then(CheckReportHead::of),
            graph: valid_graph_json.as_deref().and_then(BuildGraphHead::of),
            target_system: Some(job.target_system.clone()),
            runner_name: None,
            job_id: Some(job.id),
        };
        state
            .runner_hub
            .finish_live(proposal_id, &job.commit_id, final_run, parsed_graph);
        crate::server::lock_update::on_proposal_checks_finished(
            state,
            &job.project_id,
            proposal_id,
            &job.commit_id,
            status == CheckStatus::Passed,
        )
        .await;
    }

    json_ok(&CompleteResponse { accepted: true })
}

/// `POST /api/v1/runner/jobs/{id}/ssh-cert`
///
/// Signs at most one short-lived OpenSSH user certificate per lease attempt for an active `effect`
/// job using the project's per-project SSH CA key (§2).
pub async fn handle_ssh_cert(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Response {
    let job = match authenticate_lease(&state.db, &headers, job_id, false).await {
        Ok(j) => j,
        Err(resp) => return resp,
    };
    if job.kind != "effect" {
        return json_error(
            StatusCode::FORBIDDEN,
            "not_an_effect",
            "SSH deploy certificates are only issued for active effect jobs",
        );
    }
    let req: SshCertRequest = match read_json_body(body).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let project_row =
        match crate::server::entities::project::Entity::find_by_id(job.project_id.clone())
            .one(&state.db)
            .await
        {
            Ok(Some(p)) => p,
            Ok(None) => {
                return json_error(
                    StatusCode::NOT_FOUND,
                    "project_not_found",
                    "Project missing",
                );
            }
            Err(err) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "db_error",
                    err.to_string(),
                );
            }
        };
    let settings =
        match crate::server::ssh_ca::effective_deploy_settings(&state.db, &project_row).await {
            Ok(s) => s,
            Err(err) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "settings_error",
                    err.message,
                );
            }
        };
    if settings.ssh_principals.is_empty() {
        return json_error(
            StatusCode::CONFLICT,
            "no_ssh_principals",
            "Project has no SSH principals configured for deploy certificates",
        );
    }

    // Atomically enforce at most one certificate per lease attempt.
    let claim = state
        .db
        .execute_raw(statement(
            "UPDATE sandbox_jobs
             SET effect_cert_issued_attempt = attempt
             WHERE id = ? AND status = 'running' AND kind = 'effect'
               AND (effect_cert_issued_attempt IS NULL OR effect_cert_issued_attempt < attempt)",
            [job.id.into()],
        ))
        .await;
    match claim {
        Ok(res) if res.rows_affected() == 0 => {
            return json_error(
                StatusCode::CONFLICT,
                "cert_already_issued",
                "At most one SSH certificate may be issued per effect lease attempt",
            );
        }
        Ok(_) => {}
        Err(err) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "db_error",
                err.to_string(),
            );
        }
    }

    let max_timeout = u64::try_from(settings.effect_timeout_secs.max(60)).unwrap_or(600);
    let requested = req.remaining_timeout_secs.unwrap_or(max_timeout);
    let valid_secs = requested.min(max_timeout).saturating_add(60);

    match crate::server::ssh_ca::sign_effect_user_cert(
        state,
        &job.project_id,
        &project_row.path,
        job.id,
        &job.commit_id,
        &req.public_key,
        &settings.ssh_principals,
        valid_secs,
    )
    .await
    {
        Ok(signed) => json_ok(&SshCertResponse {
            certificate: signed.certificate_openssh,
            key_id: signed.key_id,
            ca_fingerprint: signed.ca_fingerprint,
            valid_after: signed.valid_after,
            valid_before: signed.valid_before,
        }),
        Err(err) => json_error(
            StatusCode::BAD_REQUEST,
            "ssh_cert_failed",
            format!("{err:#}"),
        ),
    }
}

/// Scans for expired remote runner leases, requeuing up to [`MAX_LEASE_ATTEMPTS`] or failing them.
pub(crate) async fn reap_expired_leases(state: &AppState, now_ms: i64) -> Result<usize, DbErr> {
    let expired = LeasedJobRow::find_by_statement(statement(
        "SELECT id, project_id, kind, commit_id, before_commit, proposal_id, proposal_number,
                status, target_system, required_labels, runner_id, lease_token_hash, attempt,
                bookmark
         FROM sandbox_jobs
         WHERE status = 'running' AND lease_expires_at IS NOT NULL AND lease_expires_at < ?",
        [now_ms.into()],
    ))
    .all(&state.db)
    .await?;

    let mut count = 0usize;
    let mut requeued_any = false;
    for job in expired {
        state.runner_hub.take_uploaded_artifacts(job.id);
        // Non-idempotent effects are never automatically retried on lease timeout.
        let max_attempts = if job.kind == "effect" {
            1
        } else {
            MAX_LEASE_ATTEMPTS
        };
        if job.attempt < max_attempts {
            let res = state
                .db
                .execute_raw(statement(
                    "UPDATE sandbox_jobs
                     SET status = 'queued',
                         runner_id = NULL,
                         lease_token_hash = NULL,
                         lease_expires_at = NULL
                     WHERE id = ? AND status = 'running'",
                    [job.id.into()],
                ))
                .await?;
            if res.rows_affected() > 0 {
                count += 1;
                requeued_any = true;
                if let Some(proposal_id) = job.proposal_id.as_deref() {
                    let _ = state
                        .db
                        .execute_raw(statement(
                            "DELETE FROM proposal_ci_runs
                             WHERE proposal_id = ? AND commit_id = ? AND status = 'running'",
                            [proposal_id.into(), job.commit_id.as_str().into()],
                        ))
                        .await;
                    state.runner_hub.finish_live(
                        proposal_id,
                        &job.commit_id,
                        CheckRun {
                            status: CheckStatus::Queued,
                            log: String::new(),
                            elapsed_ms: None,
                            report: None,
                            graph: None,
                            target_system: Some(job.target_system.clone()),
                            runner_name: None,
                            job_id: Some(job.id),
                        },
                        None,
                    );
                }
            }
        } else {
            let msg = "Remote CI runner lease timed out after retry.";
            let res = state
                .db
                .execute_raw(statement(
                    "UPDATE sandbox_jobs
                     SET status = 'error',
                         log = ?,
                         lease_token_hash = NULL,
                         lease_expires_at = NULL
                     WHERE id = ? AND status = 'running'",
                    [msg.into(), job.id.into()],
                ))
                .await?;
            if res.rows_affected() > 0 {
                count += 1;
                if let Some(proposal_id) = job.proposal_id.as_deref() {
                    let _ = state
                        .db
                        .execute_raw(statement(
                            "UPDATE proposal_ci_runs SET status = 'error', log = ?
                             WHERE proposal_id = ? AND commit_id = ? AND status = 'running'",
                            [
                                msg.into(),
                                proposal_id.into(),
                                job.commit_id.as_str().into(),
                            ],
                        ))
                        .await;
                    state.runner_hub.finish_live(
                        proposal_id,
                        &job.commit_id,
                        CheckRun {
                            status: CheckStatus::Error,
                            log: msg.to_owned(),
                            elapsed_ms: None,
                            report: None,
                            graph: None,
                            target_system: Some(job.target_system.clone()),
                            runner_name: None,
                            job_id: Some(job.id),
                        },
                        None,
                    );
                }
            }
        }
    }
    if requeued_any {
        state.runner_hub.notify_jobs();
    }
    Ok(count)
}

/// Spawns the background lease expiry reaper task.
pub(crate) fn spawn_lease_reaper(state: AppState) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(LEASE_REAP_INTERVAL);
        loop {
            interval.tick().await;
            match reap_expired_leases(&state, now_millis()).await {
                Ok(n) if n > 0 => {
                    tracing::info!(reaped = n, "reaped expired remote CI runner leases");
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(%err, "failed to reap expired CI runner leases");
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;
    use http_body_util::BodyExt as _;
    use treat::axum::http::HeaderValue;

    fn auth_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        h
    }

    async fn read_body_bytes(resp: Response) -> (StatusCode, Vec<u8>) {
        let status = resp.status();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (status, bytes)
    }

    fn make_valid_nar_bundle(store_path: &str, deriver: &str, content: &[u8]) -> Vec<u8> {
        let nar_hash = crate::server::nix_cache::nar_hash(content);
        let manifest = serde_json::json!({
            "entries": [{
                "nar_hash": nar_hash,
                "store_path": store_path,
                "nar_size": content.len(),
                "references": [],
                "deriver": deriver,
            }]
        });
        let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(manifest_bytes.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_cksum();
        tar.append_data(&mut hdr, "manifest.json", &manifest_bytes[..])
            .unwrap();

        let mut nar_hdr = tar::Header::new_gnu();
        nar_hdr.set_size(content.len() as u64);
        nar_hdr.set_mode(0o644);
        nar_hdr.set_cksum();
        tar.append_data(&mut nar_hdr, format!("nar/{nar_hash}.nar"), content)
            .unwrap();

        tar.into_inner().unwrap()
    }

    #[tokio::test]
    async fn runner_poll_isolates_project_scope_systems_and_labels() {
        let f = ProjectFixture::new("alice/demo").await;
        let project_id = rows::project_id(&*f.project().await);
        crate::tests::create_project(&f.app, "alice/other").await;
        let other_project_str: String = f
            .state
            .db
            .query_one_raw(statement(
                "SELECT id FROM projects WHERE path = 'alice/other'",
                [],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        let other_project = ProjectId::parse(&other_project_str).unwrap();

        // Queue a trunk job on `other_project` targeting aarch64-linux with label `big-ram`
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, required_labels)
                 VALUES (?, 'trunk', '1', '0000000000000000000000000000000000000001', 'aarch64-linux', '[\"big-ram\"]')",
                [other_project.as_str().into()],
            ))
            .await
            .unwrap();

        // 1. Project-scoped runner for `alice/demo` must NOT claim `alice/other`'s job
        let scoped = ci_runners::create_runner(
            &f.state.db,
            Some(&project_id),
            "demo-arm",
            &["aarch64-linux".into()],
            &["big-ram".into()],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        let poll_body = serde_json::to_vec(&PollRequest {
            systems: vec!["aarch64-linux".into()],
            labels: vec!["big-ram".into()],
            image_id: Some("img1".into()),
            version: Some("0.1.0".into()),
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let resp = handle_poll(
            &f.state,
            auth_headers(&scoped.token),
            Body::from(poll_body.clone()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // 2. Instance runner lacking `big-ram` label must NOT claim it
        let inst_small = ci_runners::create_runner(
            &f.state.db,
            None,
            "inst-small",
            &["aarch64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        let small_body = serde_json::to_vec(&PollRequest {
            systems: vec!["aarch64-linux".into()],
            labels: vec![],
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let resp = handle_poll(
            &f.state,
            auth_headers(&inst_small.token),
            Body::from(small_body),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // 3. Instance runner with matching system & label claims it
        let inst_big = ci_runners::create_runner(
            &f.state.db,
            None,
            "inst-big",
            &["aarch64-linux".into()],
            &["big-ram".into()],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        let resp = handle_poll(
            &f.state,
            auth_headers(&inst_big.token),
            Body::from(poll_body),
        )
        .await;
        let (status, bytes) = read_body_bytes(resp).await;
        assert_eq!(status, StatusCode::OK);
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claimed.target_system, "aarch64-linux");
        assert!(claimed.allow_cache_publish);
        assert!(claimed.lease_token.starts_with(LEASE_TOKEN_PREFIX));
    }

    #[tokio::test]
    async fn trunk_runner_uploads_validated_nars_and_records_builds_while_rejecting_bad_bundles() {
        let f = ProjectFixture::new("alice/cache").await;
        let mut objs = Objects::new();
        let commit = objs.commit_files(1, &[], "init", &[("flake.nix", "{ outputs = _: {}; }")]);
        f.push(objs, vec![update("main", None, Some(&commit))])
            .await;
        let commit_hex = hex::encode(commit);
        let project_id = rows::project_id(&*f.project().await);

        let runner = ci_runners::create_runner(
            &f.state.db,
            None,
            "arm-builder",
            &["aarch64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();

        // Queue trunk job for aarch64-linux
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
                 VALUES (?, 'trunk', '1:aarch64-linux', ?, 'aarch64-linux')",
                [project_id.as_str().into(), commit_hex.as_str().into()],
            ))
            .await
            .unwrap();

        let poll_body = serde_json::to_vec(&PollRequest {
            systems: vec!["aarch64-linux".into()],
            labels: vec![],
            image_id: Some("img-arm".into()),
            version: Some("0.1.0".into()),
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let (status, bytes) = read_body_bytes(
            handle_poll(&f.state, auth_headers(&runner.token), Body::from(poll_body)).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();

        // Source download returns a valid gzip archive
        let (src_status, src_bytes) = read_body_bytes(
            handle_source(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
            )
            .await,
        )
        .await;
        assert_eq!(src_status, StatusCode::OK);
        assert!(src_bytes.starts_with(&[0x1f, 0x8b]));

        // Corrupt artifact bundle is rejected with 400
        let (bad_status, _) = read_body_bytes(
            handle_artifacts(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(b"not a tar".to_vec()),
            )
            .await,
        )
        .await;
        assert_eq!(bad_status, StatusCode::BAD_REQUEST);

        // Valid NAR bundle is accepted and signed by host
        let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo.drv";
        let out_path = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-demo";
        let nar = make_valid_nar_bundle(out_path, drv, b"hello-nar-bytes");
        let (art_status, art_bytes) = read_body_bytes(
            handle_artifacts(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(nar),
            )
            .await,
        )
        .await;
        assert_eq!(
            art_status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&art_bytes)
        );
        let art_resp: ArtifactUploadResponse = serde_json::from_slice(&art_bytes).unwrap();
        assert_eq!(art_resp.published, 1);

        // Complete the job with the manifest referencing that derivation
        let manifest_json = serde_json::json!({
            "description": "demo",
            "stats": { "allocated_bytes": 1, "thunks": 2, "function_calls": 3 },
            "outputs": [{
                "kind": "packages",
                "system": "aarch64-linux",
                "name": "default",
                "derivation": drv,
                "fingerprint": null
            }]
        })
        .to_string();
        let complete_body = serde_json::to_vec(&CompleteRequest {
            status: RunnerJobStatus::Passed,
            manifest_json: Some(manifest_json),
            report_json: None,
            graph_json: None,
            result_json: None,
            log_tail: "built ok\n".into(),
            elapsed_ms: Some(1234),
            image_id: Some("img-arm".into()),
        })
        .unwrap();
        let (comp_status, _) = read_body_bytes(
            handle_complete(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(complete_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(comp_status, StatusCode::OK);

        // Idempotent retry succeeds
        let (retry_status, _) = read_body_bytes(
            handle_complete(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(complete_body),
            )
            .await,
        )
        .await;
        assert_eq!(retry_status, StatusCode::OK);

        // The stats of the evaluation came with its manifest
        let eval_stats: Option<String> = f
            .state
            .db
            .query_one_raw(statement(
                "SELECT eval_stats FROM sandbox_jobs WHERE id = ?",
                [claimed.job_id.parse::<i64>().unwrap().into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(
            eval_stats.as_deref(),
            Some(
                r#"{"allocatedBytes":1,"thunks":2,"functionCalls":3,"durationMs":null,"peakRssBytes":null}"#
            )
        );

        // Verify shelter_builds recorded the aarch64-linux package
        let project = f.project().await;
        let builds = project
            .storage
            .read_builds(project.id, &commit_hex)
            .await
            .unwrap();
        assert_eq!(builds.len(), 1);
        assert_eq!(builds[0].system, "aarch64-linux");
        assert_eq!(builds[0].attr, "default");
        assert_eq!(builds[0].store_path, out_path);
    }

    #[tokio::test]
    async fn runners_evaluate_visited_pages_before_proposal_tips() {
        let f = ProjectFixture::new("alice/order").await;
        let project_id = rows::project_id(&*f.project().await);
        let runner = ci_runners::create_runner(
            &f.state.db,
            None,
            "order",
            &["x86_64-linux".into()],
            &[],
            4,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        for (kind, commit, proposal) in [
            ("eval", "tip", Some(1)),
            ("eval", "visit", None),
            ("trunk", "trunk", None),
        ] {
            f.state
                .db
                .execute_raw(statement(
                    "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, proposal_number)
                     VALUES (?1, ?2, ?3, ?3, ?4)",
                    [
                        project_id.as_str().into(),
                        kind.into(),
                        commit.into(),
                        proposal.into(),
                    ],
                ))
                .await
                .unwrap();
        }
        let row = ci_runners::find_by_token(&f.state.db, &runner.token)
            .await
            .unwrap()
            .unwrap();
        for expected in ["trunk", "visit", "tip"] {
            let job = try_claim_job(&f.state, &row, &["x86_64-linux".into()], &[])
                .await
                .unwrap()
                .unwrap();
            assert_eq!(job.commit_id, expected);
        }
    }

    #[tokio::test]
    async fn lease_reaper_requeues_once_then_marks_error_and_artifacts_forbidden_on_eval() {
        let f = ProjectFixture::new("alice/reap").await;
        let project_id = rows::project_id(&*f.project().await);
        let runner = ci_runners::create_runner(
            &f.state.db,
            None,
            "flaky",
            &["x86_64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();

        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id)
                 VALUES (?, 'eval', 'k1', '0000000000000000000000000000000000000002')",
                [project_id.as_str().into()],
            ))
            .await
            .unwrap();

        let poll = || {
            serde_json::to_vec(&PollRequest {
                systems: vec!["x86_64-linux".into()],
                labels: vec![],
                image_id: None,
                version: None,
                active_jobs: 0,
                max_jobs: 1,
                wait_secs: Some(0),
            })
            .unwrap()
        };

        // Attempt 1 claim
        let (st, bytes) = read_body_bytes(
            handle_poll(&f.state, auth_headers(&runner.token), Body::from(poll())).await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();
        assert!(!claimed.allow_cache_publish);

        // Eval job is forbidden from uploading artifacts
        let (art_st, _) = read_body_bytes(
            handle_artifacts(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(vec![]),
            )
            .await,
        )
        .await;
        assert_eq!(art_st, StatusCode::FORBIDDEN);

        // Expire lease in the future -> requeued (attempt 1 < 2)
        let reaped = reap_expired_leases(&f.state, now_millis() + 120_000)
            .await
            .unwrap();
        assert_eq!(reaped, 1);

        // Attempt 2 claim
        let (st2, _) = read_body_bytes(
            handle_poll(&f.state, auth_headers(&runner.token), Body::from(poll())).await,
        )
        .await;
        assert_eq!(st2, StatusCode::OK);

        // Expire lease again -> permanently marked `error`
        let reaped2 = reap_expired_leases(&f.state, now_millis() + 240_000)
            .await
            .unwrap();
        assert_eq!(reaped2, 1);

        let status: String = f
            .state
            .db
            .query_one_raw(statement(
                "SELECT status FROM sandbox_jobs WHERE id = ?",
                [claimed.job_id.parse::<i64>().unwrap().into()],
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(status, "error");
    }

    #[tokio::test]
    async fn runner_cannot_spoof_labels_in_poll_request() {
        let f = ProjectFixture::new("alice/spoof").await;
        let project_id = rows::project_id(&*f.project().await);
        // Queue a job requiring server-assigned label `effects`.
        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, required_labels)
                 VALUES (?, 'trunk', '1', '0000000000000000000000000000000000000001', 'x86_64-linux', '[\"effects\"]')",
                [project_id.as_str().into()],
            ))
            .await
            .unwrap();

        // Register a runner with NO labels.
        let untrusted = ci_runners::create_runner(
            &f.state.db,
            None,
            "untrusted-runner",
            &["x86_64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();

        // Runner tries to self-advertise `labels: ["effects"]` in PollRequest.
        let spoof_body = serde_json::to_vec(&PollRequest {
            systems: vec!["x86_64-linux".into()],
            labels: vec!["effects".into()],
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let resp = handle_poll(
            &f.state,
            auth_headers(&untrusted.token),
            Body::from(spoof_body),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        // Verify DB labels were NOT overwritten by the spoofed PollRequest.
        let row = ci_runners::find_by_token(&f.state.db, &untrusted.token)
            .await
            .unwrap()
            .unwrap();
        assert!(row.parsed_labels().is_empty());
    }

    #[tokio::test]
    async fn remote_runner_downloads_authorized_pinned_trees_and_refuses_ungranted_private() {
        use sea_orm::{
            ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, IntoActiveModel as _,
            QueryFilter as _, Set,
        };

        let f = ProjectFixture::new("alice/web-c2").await;
        crate::tests::create_project(&f.app, "alice/dep-c2").await;
        crate::tests::set_owner(&f.state, "alice/dep-c2", &f.alice).await;

        let web_id = rows::project_id(&*f.project().await);
        let dep_row = crate::server::entities::project::Entity::find()
            .filter(crate::server::entities::project::Column::Path.eq("alice/dep-c2"))
            .one(&f.state.db)
            .await
            .unwrap()
            .unwrap();
        let dep_id = dep_row.id.clone();

        // Push a commit to alice/dep-c2.
        let mut dep_objs = Objects::new();
        let dep_commit = dep_objs.commit_files(1, &[], "dep", &[("lib.nix", "{ ok = true; }")]);
        let dep_rev = hex::encode(&dep_commit);
        let push_dep = crate::tests::push_request(
            dep_objs.finish(),
            vec![update("main", None, Some(&dep_commit))],
        );
        let reply = crate::tests::send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/dep-c2")),
            Some(&f.alice.bearer()),
            prost::Message::encode_to_vec(&push_dep),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);

        // Push a commit to alice/web-c2 pinning alice/dep-c2 in flake.lock.
        let hash = "sha256-5AIVFLRcx8YAwbFTVPTs7YhwJH7JyHfAQsvXmpovcXI=";
        let origin = &f.state.auth_runtime.origin;
        let lock = format!(
            r#"{{
              "version": 7,
              "root": "root",
              "nodes": {{
                "root": {{"inputs": {{"dep": "dep"}}}},
                "dep": {{"locked": {{
                  "type": "git",
                  "url": "{origin}/alice/dep-c2.git",
                  "rev": "{dep_rev}",
                  "narHash": "{hash}"
                }}}}
              }}
            }}"#
        );
        let mut web_objs = Objects::new();
        let web_commit = web_objs.commit_files(
            2,
            &[],
            "web",
            &[("flake.nix", "{ outputs = _: {}; }"), ("flake.lock", &lock)],
        );
        let web_rev = hex::encode(&web_commit);
        f.push(web_objs, vec![update("main", None, Some(&web_commit))])
            .await;

        // Make alice/dep-c2 private.
        let mut active = dep_row.into_active_model();
        active.visibility = Set(crate::server::enums::ProjectVisibility::Private);
        active.update(&f.state.db).await.unwrap();

        let runner = ci_runners::create_runner(
            &f.state.db,
            None,
            "c2-runner",
            &["x86_64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();

        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
                 VALUES (?, 'trunk', 'c2-1', ?, 'x86_64-linux')",
                [web_id.as_str().into(), web_rev.as_str().into()],
            ))
            .await
            .unwrap();

        let poll_body = serde_json::to_vec(&PollRequest {
            systems: vec!["x86_64-linux".into()],
            labels: vec![],
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let (st, bytes) = read_body_bytes(
            handle_poll(&f.state, auth_headers(&runner.token), Body::from(poll_body)).await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claimed.pinned_trees.len(), 1);
        assert_eq!(claimed.pinned_trees[0].nar_hash, hash);

        // Without grant: 403 input_denied without leaking "dep-c2".
        let (deny_st, deny_bytes) = read_body_bytes(
            handle_pinned_tree(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                "0",
            )
            .await,
        )
        .await;
        assert_eq!(deny_st, StatusCode::FORBIDDEN);
        let deny_text = String::from_utf8_lossy(&deny_bytes);
        assert!(!deny_text.contains("dep-c2"), "{deny_text}");

        // With grant: 200 gzip archive.
        crate::server::ci_shelter_pins::grant_input_access(
            &f.state,
            &dep_id,
            &web_id,
            &f.alice.user.id,
        )
        .await
        .unwrap();
        let (ok_st, ok_bytes) = read_body_bytes(
            handle_pinned_tree(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                "0",
            )
            .await,
        )
        .await;
        assert_eq!(ok_st, StatusCode::OK);
        assert!(ok_bytes.starts_with(&[0x1f, 0x8b]));
    }

    #[tokio::test]
    async fn ssh_cert_endpoint_issues_at_most_one_cert_per_effect_lease_attempt() {
        let f = ProjectFixture::new("alice/eff-cert").await;
        let project_id = rows::project_id(&*f.project().await);
        // Configure deploy SSH principals.
        sea_orm::ActiveModelTrait::insert(
            crate::server::entities::project_deploy_setting::ActiveModel {
                project_id: sea_orm::Set(project_id.clone()),
                deploy_bookmarks: sea_orm::Set(serde_json::json!(["main"])),
                ssh_principals: sea_orm::Set(serde_json::json!(["deploy"])),
                known_hosts: sea_orm::Set(String::new()),
                allowed_deploy_hosts: sea_orm::Set(serde_json::json!([])),
                effect_timeout_secs: sea_orm::Set(300),
                dry_run_ssh_enabled: sea_orm::Set(false),
                dry_run_ssh_principals: sea_orm::Set(serde_json::json!([])),
                updated_at: sea_orm::Set(chrono::Utc::now()),
            },
            &f.state.db,
        )
        .await
        .unwrap();

        let runner = ci_runners::create_runner(
            &f.state.db,
            Some(&project_id),
            "eff-runner",
            &["x86_64-linux".into()],
            &[],
            1,
            f.alice.user.id.as_str(),
        )
        .await
        .unwrap();
        // Mark runner trusted_for_effects = 1.
        f.state
            .db
            .execute_raw(statement(
                "UPDATE ci_runners SET trusted_for_effects = 1 WHERE id = ?",
                [runner.runner.id.as_str().into()],
            ))
            .await
            .unwrap();

        f.state
            .db
            .execute_raw(statement(
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name)
                 VALUES (?, 'effect', '1:main:deploy', '0123456789abcdef0123456789abcdef01234567', 'x86_64-linux', 'main', 'deploy')",
                [project_id.as_str().into()],
            ))
            .await
            .unwrap();

        let poll_body = serde_json::to_vec(&PollRequest {
            systems: vec!["x86_64-linux".into()],
            labels: vec![],
            image_id: None,
            version: None,
            active_jobs: 0,
            max_jobs: 1,
            wait_secs: Some(0),
        })
        .unwrap();
        let (st, bytes) = read_body_bytes(
            handle_poll(&f.state, auth_headers(&runner.token), Body::from(poll_body)).await,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claimed.kind, RunnerJobKind::Effect);

        let (_sk, pub_openssh) =
            crate::server::ssh_ca::EphemeralSshAgentBuilder::generate_ephemeral_ed25519().unwrap();
        let req_bytes = serde_json::to_vec(&SshCertRequest {
            public_key: pub_openssh,
            remaining_timeout_secs: Some(240),
        })
        .unwrap();

        // First request succeeds and returns a valid cert.
        let (st1, body1) = read_body_bytes(
            handle_ssh_cert(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(req_bytes.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(st1, StatusCode::OK, "{}", String::from_utf8_lossy(&body1));
        let cert_resp: SshCertResponse = serde_json::from_slice(&body1).unwrap();
        assert!(cert_resp.key_id.contains("alice/eff-cert"));
        assert!(cert_resp.valid_before <= cert_resp.valid_after + 30 + 240 + 60 + 5);

        // Second request on the same lease attempt is rejected with 409 Conflict.
        let (st2, body2) = read_body_bytes(
            handle_ssh_cert(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(req_bytes),
            )
            .await,
        )
        .await;
        assert_eq!(st2, StatusCode::CONFLICT);
        assert!(String::from_utf8_lossy(&body2).contains("cert_already_issued"));
    }
}
