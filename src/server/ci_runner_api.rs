//! Server-side HTTP dispatcher for remote `shelter-runner` daemons (`/api/v1/runner/*`).
//!
//! A runner long-polls for a job (`/poll`), which leases it. With the lease's token it then fetches the
//! job's sources, asks what to build (`/plan`), reports the output so far (`/progress`), uploads files
//! (`/artifacts`, `/files`), and ends the job (`/complete`). A lease lasts as long as the runner sends
//! heartbeats and may take such a job; the reaper gives the job of a lost lease to another runner. Every
//! request asks anew whether the runner may still work ([`ci_runners::active`]), one with a long body
//! again once that has arrived.
//!
//! What a finished job means is decided by the functions of [`ci_automation`] that this server's own
//! jobs go through too.

use std::collections::HashMap;
use std::collections::btree_map::{BTreeMap, Entry};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use jj_lib::backend::CommitId;
use parking_lot::Mutex;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult, QueryResult};
use shelter_proto::runner::{
    BuildPlan, ClaimedJob, CompleteRequest, CompleteResponse, DEFAULT_LEASE_TTL_SECS,
    DEFAULT_POLL_TIMEOUT_SECS, HeartbeatRequest, HeartbeatResponse, JobLimits, LEASE_TOKEN_PREFIX,
    PinnedTreeRef, PlanRequest, PollAnswer, PollRequest, ProgressRequest, ProgressResponse,
    RUNNER_API_PREFIX, RUNNER_PROTOCOL, RunnerFileKind, RunnerJobKind, RunnerJobStatus,
    SshCertRequest, SshCertResponse, normalize_labels, normalize_systems,
};
use tokio::sync::{Notify, watch};
use treat::axum::Json;
use treat::axum::body::Body;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::{IntoResponse, Response};

use crate::AppState;
use crate::server::ci::{self, CheckRun, CheckStatus, LiveRunState};
use crate::server::ci_automation::{
    self, Holder, JOB_ORDER, JOB_ROW, Job, JobKind, Outcome, TrunkArtifacts,
};
use crate::server::ci_cache;
use crate::server::ci_effects;
use crate::server::ci_graph::{BuildGraph, BuildGraphHead};
use crate::server::ci_manifest;
use crate::server::ci_manifest::{FlakeChange, Manifest};
use crate::server::ci_report::read_report;
use crate::server::ci_runner_files::{
    Uploads, read_published, remove_uploads, sweep_uploads, upload_dir, uploaded_artifacts,
    uploaded_site,
};
use crate::server::ci_runners::{self, RunnerRow};
use crate::server::ci_scratch;
use crate::server::ci_shelter_pins;
use crate::server::db::write_txn;
use crate::server::project::Project;
use crate::server::projects::project_of_job;
use crate::server::query::{exists, scalar, statement};
use crate::server::repo::snapshot::Snapshot;
use crate::server::secrets::{self, SecretUse};
use crate::server::storage::now_millis;
use crate::server::typeid::ProjectId;

/// Maximum JSON request body size (4 MiB).
const MAX_JSON_BODY: usize = 4 << 20;

/// The result of a job holds its manifest, report, build graph, closures and logs.
const MAX_COMPLETE_BODY: usize = 24 << 20;

/// How often in a row a job goes to runners that never say that they have it, before it ends: else nobody
/// would see why it doesn't run.
const MAX_UNCONFIRMED: i64 = 5;

/// Interval at which the lease reaper scans for expired running leases.
const LEASE_REAP_INTERVAL: Duration = Duration::from_secs(15);

/// The live output of a remote job that a page follows.
struct LiveJob {
    /// The proposal's ID, or [`ci_scratch::live_key`].
    key: String,
    commit: String,
    attempt: i64,
    output: watch::Sender<Arc<LiveRunState>>,
}

/// In-memory coordination hub shared across `AppState`:
/// - Wakes long-polling runners immediately when jobs are enqueued or re-queued.
/// - Bridges remote `/progress` updates into browser SSE `/api/ci/events`.
/// - Knows which jobs are being completed.
#[derive(Clone, Default)]
pub struct CiRunnerHub {
    job_notify: Arc<Notify>,
    /// By job.
    live: Arc<Mutex<BTreeMap<i64, LiveJob>>>,
    /// A lock for each job that `/complete` works on. The reaper leaves these alone.
    completing: Arc<Mutex<HashMap<i64, Arc<tokio::sync::Mutex<()>>>>>,
    pub(super) uploads: Arc<Uploads>,
}

impl CiRunnerHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wakes all long-polling runners so newly queued or re-queued jobs are claimed immediately.
    pub fn notify_jobs(&self) {
        self.job_notify.notify_waiters();
    }

    /// Whether `/complete` works on `job`, whose result is here then.
    pub(super) fn is_completing(&self, job: i64) -> bool {
        self.completing.lock().contains_key(&job)
    }

    /// Subscribes to the live output of a remote job of the proposal or scratch run `key`, if one is
    /// currently running. With jobs for several systems it is the one that was queued first.
    pub(crate) fn subscribe_live(
        &self,
        key: &str,
        commit: &str,
    ) -> Option<watch::Receiver<Arc<LiveRunState>>> {
        let live = self.live.lock();
        let mut jobs = live.values();
        let job = jobs.find(|job| job.key == key && job.commit == commit)?;
        Some(job.output.subscribe())
    }

    pub(super) fn live(&self, job: i64) -> Option<Arc<LiveRunState>> {
        Some(self.live.lock().get(&job)?.output.borrow().clone())
    }

    /// Shows `run` as the output of `job`, also when this server did not see the job start.
    fn set_live(&self, job: &Job, run: LiveRunState) {
        let Some(key) = live_key(job) else { return };
        let run = Arc::new(run);
        match self.live.lock().entry(job.id) {
            // Another runner has the job by now.
            Entry::Occupied(entry) if entry.get().attempt > job.attempt => {}
            Entry::Occupied(mut entry) => {
                entry.get_mut().attempt = job.attempt;
                entry.get().output.send_replace(run);
            }
            Entry::Vacant(entry) => {
                entry.insert(LiveJob {
                    key,
                    commit: job.commit_id.clone(),
                    attempt: job.attempt,
                    output: watch::channel(run).0,
                });
            }
        }
    }

    /// Ends the live output of the deleted job `job`, whatever attempt it is of.
    pub(super) fn drop_live(&self, job: i64) {
        self.live.lock().remove(&job);
    }

    /// Ends the live output of `job`. Who follows it then reads how it stands from the database.
    fn finish_live(&self, job: &Job) {
        if let Entry::Occupied(entry) = self.live.lock().entry(job.id)
            && entry.get().attempt <= job.attempt
        {
            entry.remove();
        }
    }
}

/// The answer to a request, or why there is none.
pub type Answer = Result<Response, Response>;

pub(super) fn json_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let body = serde_json::json!({ "error": code, "message": message.into() });
    (status, Json(body)).into_response()
}

fn unauthorized(code: &str, message: &str) -> Response {
    json_error(StatusCode::UNAUTHORIZED, code, message)
}

pub(super) fn bad_request(code: &str, message: impl std::fmt::Display) -> Response {
    json_error(StatusCode::BAD_REQUEST, code, format!("{message:#}"))
}

pub(super) fn json_ok<T: serde::Serialize>(value: &T) -> Answer {
    Ok(Json(value).into_response())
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

pub(super) fn internal(error: impl std::fmt::Display) -> Response {
    json_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        format!("{error:#}"),
    )
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    body: Body,
    max: usize,
) -> Result<T, Response> {
    let bytes = treat::axum::body::to_bytes(body, max).await.map_err(|_| {
        json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "Request body exceeds limit",
        )
    })?;
    serde_json::from_slice(&bytes)
        .map_err(|error| bad_request("invalid_json", format!("Invalid JSON payload: {error}")))
}

/// A job that a runner has or had, by its lease token.
#[derive(Clone, Debug)]
pub(super) struct Lease {
    pub(super) job: Job,
    /// The hash of the token.
    hash: String,
    pub(super) runner: String,
    /// Whose uploads it counts among: those of the user who answers for a project's own runner, or those
    /// for the project on a runner that an admin or the operator answers for.
    pub(super) uploader: String,
    running: bool,
    /// Whether the runner said that it has the job. If not, it never started: the answer to its poll got
    /// lost, or the runner stopped at that moment.
    confirmed: bool,
    /// How often in a row that happened before.
    unconfirmed: i64,
    expires_at: Option<i64>,
    /// Whether the runner may still have the job, see [`ci_runners::keeps_job`].
    allowed: bool,
}

impl FromQueryResult for Lease {
    fn from_query_result(row: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            job: Job::from_query_result(row, prefix)?,
            hash: row.try_get(prefix, "lease_token_hash")?,
            runner: row.try_get(prefix, "runner_id")?,
            uploader: row.try_get(prefix, "uploader")?,
            running: row.try_get::<String>(prefix, "status")? == "running",
            confirmed: row.try_get(prefix, "lease_confirmed")?,
            unconfirmed: row.try_get(prefix, "unconfirmed")?,
            expires_at: row.try_get(prefix, "lease_expires_at")?,
            allowed: row.try_get(prefix, "allowed")?,
        })
    }
}

impl Lease {
    /// The leases for which `condition` holds.
    fn select(condition: &str) -> String {
        format!(
            "SELECT {JOB_ROW}, status, runner_id, lease_token_hash, lease_confirmed, unconfirmed,
                    lease_expires_at,
                    coalesce((SELECT r.owner_id FROM ci_runners r WHERE r.id = runner_id
                              AND r.scope_project_id IS NOT NULL AND r.owner_id <> 'server'),
                             project_id) AS uploader,
                    {} AS allowed
             FROM sandbox_jobs WHERE {condition} AND lease_token_hash IS NOT NULL
                 AND runner_id IS NOT NULL",
            ci_runners::keeps_job()
        )
    }

    /// The lease with the token hash `hash` of the job `id`, if the job still runs under it.
    async fn running(db: &DatabaseConnection, id: i64, hash: &str) -> Result<Option<Self>, DbErr> {
        let sql = Self::select("id = ? AND lease_token_hash = ? AND status = 'running'");
        Self::find_by_statement(statement(sql, [id.into(), hash.into()]))
            .one(db)
            .await
    }

    /// Whether the job is an effect that may have changed something already.
    fn started_effect(&self) -> bool {
        self.job.kind == JobKind::Effect && self.confirmed
    }

    /// Where the job's uploads wait for its end. Each attempt has its own.
    pub(super) fn uploads(&self, state: &AppState) -> PathBuf {
        upload_dir(state, &self.job)
    }
}

fn live_key(job: &Job) -> Option<String> {
    match job.kind {
        JobKind::Proposal => job.proposal_id.clone(),
        JobKind::Scratch => Some(ci_scratch::live_key(job.id)),
        _ => None,
    }
}

/// The lease of the request's token, which may be over.
async fn find_lease(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
) -> Result<Lease, Response> {
    let job_id: i64 = raw_job_id
        .parse()
        .map_err(|_| json_error(StatusCode::BAD_REQUEST, "bad_job_id", "Invalid job ID"))?;
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized(
            "missing_token",
            "Missing Authorization: Bearer <lease_token>",
        ));
    };
    if !token.starts_with(LEASE_TOKEN_PREFIX) {
        return Err(unauthorized(
            "invalid_token",
            "Expected a job lease bearer token",
        ));
    }
    let sql = Lease::select("id = ? AND lease_token_hash = ?");
    let hash = ci_runners::hash_token(token);
    Lease::find_by_statement(statement(sql, [job_id.into(), hash.into()]))
        .one(db)
        .await
        .map_err(internal)?
        .ok_or_else(|| {
            unauthorized(
                "invalid_lease",
                "Lease token is invalid or the job has gone to another runner",
            )
        })
}

/// The lease of the request's token, if the runner still has the job. One it may no longer have is
/// not `allowed`, which only a heartbeat needs to know apart.
async fn live_lease(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
) -> Result<Lease, Response> {
    let lease = find_lease(db, headers, raw_job_id).await?;
    if !lease.running || lease.expires_at.is_none_or(|at| at <= now_millis()) {
        return Err(json_error(
            StatusCode::CONFLICT,
            "lease_inactive",
            "The job's lease is over",
        ));
    }
    Ok(lease)
}

/// Like [`live_lease`], for a runner that may have the job.
pub(super) async fn active_lease(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
) -> Result<Lease, Response> {
    let lease = live_lease(db, headers, raw_job_id).await?;
    if !lease.allowed {
        return Err(json_error(
            StatusCode::CONFLICT,
            "runner_disabled",
            "The runner may no longer run this job",
        ));
    }
    Ok(lease)
}

/// The JSON `body` of a request about a job, and its [`live_lease`] once the body is here. A sender can
/// take its time with that, and lose the job meanwhile.
async fn lease_and_body<T: serde::de::DeserializeOwned>(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
    body: Body,
) -> Result<(Lease, T), Response> {
    // Nobody else gets to send one.
    live_lease(db, headers, raw_job_id).await?;
    let body = read_json_body(body, MAX_JSON_BODY).await?;
    Ok((live_lease(db, headers, raw_job_id).await?, body))
}

/// Like [`lease_and_body`], for a runner that may have the job.
async fn active_lease_and_body<T: serde::de::DeserializeOwned>(
    db: &DatabaseConnection,
    headers: &HeaderMap,
    raw_job_id: &str,
    body: Body,
) -> Result<(Lease, T), Response> {
    active_lease(db, headers, raw_job_id).await?;
    let body = read_json_body(body, MAX_JSON_BODY).await?;
    Ok((active_lease(db, headers, raw_job_id).await?, body))
}

pub(super) async fn open_snapshot(
    state: &AppState,
    project: &ProjectId,
) -> Result<Snapshot, Response> {
    let opened = state.registry.snapshot_by_id(project.storage_id());
    opened.await.map_err(|error| {
        json_error(
            StatusCode::NOT_FOUND,
            "project_missing",
            format!("Could not open project: {error}"),
        )
    })
}

fn unknown_runner() -> Response {
    unauthorized("invalid_token", "Unknown or revoked runner token")
}

/// `POST /api/v1/runner/poll`
pub async fn handle_poll(state: &AppState, headers: HeaderMap, body: Body) -> Answer {
    let token = bearer_token(&headers).ok_or_else(|| {
        unauthorized(
            "missing_token",
            "Missing Authorization: Bearer <runner_token>",
        )
    })?;
    let runner = ci_runners::find_by_token(&state.db, token)
        .await
        .map_err(internal)?
        .ok_or_else(unknown_runner)?;
    let req: PollRequest = read_json_body(body, MAX_JSON_BODY).await?;

    let reported_systems = match normalize_systems(&req.systems) {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => runner.parsed_systems(),
        Err(msg) => return Err(bad_request("bad_system", msg)),
    };
    // Validate any labels sent by the runner for wire sanity, but NEVER let a runner overwrite
    // server-assigned `ci_runners.labels` (prevents untrusted runners from self-asserting labels
    // to claim restricted jobs).
    if let Err(msg) = normalize_labels(&req.labels) {
        return Err(bad_request("bad_label", msg));
    }
    // Not for a runner that is stopped or was taken over, also while its request arrived: proposals are
    // checked on the systems that this says.
    let sql = format!(
        "UPDATE ci_runners AS r
         SET last_seen_at = ?, active_jobs = ?, concurrency = ?,
             systems = ?, protocol = ?,
             image_id = COALESCE(?, image_id),
             version = COALESCE(?, version)
         WHERE r.token_hash = ? AND {} IS NULL",
        ci_runners::STOPPED
    );
    let updated = state
        .db
        .execute_raw(statement(
            sql,
            [
                now_millis().into(),
                i64::from(req.active_jobs).into(),
                i64::from(req.max_jobs.clamp(1, 64)).into(),
                serde_json::json!(reported_systems).to_string().into(),
                i64::from(req.protocol).into(),
                req.image_id.clone().into(),
                req.version.clone().into(),
                runner.token_hash.as_str().into(),
            ],
        ))
        .await
        .map_err(internal)?;
    if updated.rows_affected() == 0 {
        return Err(refuse_poll(&state.db, &runner).await);
    }

    if req.protocol != RUNNER_PROTOCOL {
        let update = if req.protocol < RUNNER_PROTOCOL {
            "Update shelter-runner to the version of the server"
        } else {
            "Update the server before its runners"
        };
        return Err(json_error(
            StatusCode::UPGRADE_REQUIRED,
            "runner_outdated",
            format!(
                "This server speaks version {RUNNER_PROTOCOL} of the runner protocol, and this runner \
                 (shelter-runner {}) version {}. {update}.",
                req.version.as_deref().unwrap_or("of an unknown version"),
                req.protocol.max(1)
            ),
        ));
    }
    let mut clears = ci_runners::note_cleared(&state.db, &runner.id, &req.cleared)
        .await
        .map_err(internal)?;
    clears.retain(|clear| !req.clearing.contains(clear));
    if !clears.is_empty() {
        return json_ok(&PollAnswer::ClearCaches { clears });
    }
    let full = req.active_jobs >= req.max_jobs.max(1);

    let wait_secs = req
        .wait_secs
        .unwrap_or(DEFAULT_POLL_TIMEOUT_SECS)
        .min(DEFAULT_POLL_TIMEOUT_SECS);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs);

    while !state.background.is_closing() {
        // Before the look at the database, so that no job is missed.
        let notified = state.runner_hub.job_notify.notified();
        // A paused runner waits here like one for which there is nothing, until it is resumed.
        // Nor does a stopping server give out jobs, whose reports its exit would cut off. The poll waits
        // on, as the runner would ask again at once.
        if !full
            && !state.background.is_stopping()
            && let Some(claimed) = try_claim_job(state, &runner).await.map_err(internal)?
        {
            // Until its next heartbeat says so itself.
            let busy = state.db.execute_raw(statement(
                "UPDATE ci_runners SET active_jobs = active_jobs + 1 WHERE id = ?",
                [runner.id.as_str().into()],
            ));
            if let Err(error) = busy.await {
                tracing::warn!(runner = %runner.id, "could not count a runner's jobs: {error}");
            }
            return json_ok(&PollAnswer::Job(Box::new(claimed)));
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        let wait = tokio::time::timeout_at(deadline, notified);
        state.background.until_close(wait).await;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The answer to a poll of `runner`, which is stopped, or has another token by now.
async fn refuse_poll(db: &DatabaseConnection, runner: &RunnerRow) -> Response {
    let seen = db.execute_raw(statement(
        "UPDATE ci_runners SET last_seen_at = ? WHERE token_hash = ?",
        [now_millis().into(), runner.token_hash.as_str().into()],
    ));
    match seen.await {
        Ok(seen) if seen.rows_affected() > 0 => {}
        Ok(_) => return unknown_runner(),
        Err(error) => return internal(error),
    }
    let who = if runner.scope_project_id.is_some() {
        "a maintainer of the project can take it over in the project's settings"
    } else {
        "a server admin can take it over in the server's settings"
    };
    json_error(
        StatusCode::FORBIDDEN,
        "runner_stopped",
        format!(
            "Whoever registered the runner {:?} may no longer do that, so it gets no work: {who}, \
             which gives it a new token.",
            runner.name
        ),
    )
}

/// Leases the most urgent queued job that `runner` may take. One whose inputs it can't get ends, unless the
/// next try may get them.
async fn try_claim_job(state: &AppState, runner: &RunnerRow) -> anyhow::Result<Option<ClaimedJob>> {
    // One statement, so that everything still holds when the job starts: two runners can't start two
    // effects of a bookmark, and a poll that began before the runner was disabled or taken over gets
    // nothing.
    let sql = format!(
        "UPDATE sandbox_jobs
         SET status = 'running', runner_id = ?1, lease_token_hash = ?2, lease_expires_at = ?3,
             lease_confirmed = 0, attempt = attempt + 1, log = NULL
         WHERE id = (SELECT j.id FROM sandbox_jobs j JOIN ci_runners r ON r.id = ?1 AND r.token_hash = ?4
                     WHERE {} ORDER BY {JOB_ORDER} LIMIT 1)
         RETURNING {JOB_ROW}",
        ci_runners::takes_job()
    );
    loop {
        let token = ci_runners::mint_token(LEASE_TOKEN_PREFIX)?;
        let hash = ci_runners::hash_token(&token);
        let values = [
            runner.id.as_str().into(),
            hash.as_str().into(),
            lease_end().into(),
            runner.token_hash.as_str().into(),
        ];
        let job = Job::find_by_statement(statement(&sql, values))
            .one(&state.db)
            .await?;
        let Some(job) = job else {
            return Ok(None);
        };
        match prepare_claimed(state, runner, &job, token).await {
            Ok(claimed) => {
                // It has secrets, and took a while to put together.
                match Lease::running(&state.db, job.id, &hash).await? {
                    Some(lease) if lease.allowed => return Ok(Some(claimed)),
                    Some(lease) => {
                        let reason = "The runner may no longer run this job.";
                        lose_job(state, &lease, Loss::Withdrawn, reason, None).await?;
                    }
                    None => {}
                }
                return Ok(None);
            }
            Err(error) if ci_automation::is_passing(&error) => {
                if let Some(lease) = Lease::running(&state.db, job.id, &hash).await? {
                    let reason = format!("This server could not prepare the job: {error:#}.");
                    lose_job(state, &lease, Loss::Unprepared, &reason, None).await?;
                }
                return Err(error);
            }
            Err(error) => {
                let outcome = Outcome::without_manifest(CheckStatus::Error, format!("{error:#}"));
                store_end(state, &job, Holder::Lost(&hash), outcome, None).await?;
            }
        }
    }
}

/// When a lease that is renewed now ends.
fn lease_end() -> i64 {
    now_millis() + DEFAULT_LEASE_TTL_SECS as i64 * 1000
}

/// What the runner gets of the just claimed `job`.
async fn prepare_claimed(
    state: &AppState,
    runner: &RunnerRow,
    job: &Job,
    lease_token: String,
) -> anyhow::Result<ClaimedJob> {
    let kind = match job.kind {
        // To a runner, a deploy bookmark is a trunk that publishes nothing.
        JobKind::Trunk | JobKind::Deploy => RunnerJobKind::Trunk,
        JobKind::Proposal => RunnerJobKind::ProposalCheck,
        JobKind::Eval => RunnerJobKind::Eval,
        JobKind::Effect => RunnerJobKind::Effect,
        JobKind::Scratch => RunnerJobKind::Scratch,
        JobKind::Reproducibility => RunnerJobKind::Reproducibility,
        JobKind::Cache => RunnerJobKind::Cache,
    };
    let effect = match job.kind {
        JobKind::Effect => Some(ci_effects::effect_config(state, job).await?),
        JobKind::Scratch => ci_effects::dry_run_template(state, job).await?,
        _ => None,
    };
    // The VM of an effect gets no sources, but one without a stored closure is built first.
    let staged = job.kind == JobKind::Effect && effect.as_ref().is_some_and(|e| e.closure_staged);
    let mut cache = job.project_id.as_str().to_owned();
    let (mut pinned_trees, mut extra_fetch_hosts, mut fetch_credentials) = Default::default();
    if !staged {
        let inputs = ci_shelter_pins::job_inputs(state, &job.project_id, &job.commit_id).await?;
        ensure!(
            inputs.credentials.is_none()
                || ci_runners::is_trusted(&state.db, &runner.id, &job.project_id).await?,
            "The project's private inputs need a runner that may have its secrets"
        );
        cache = inputs.cache;
        let trees = inputs.shelter.into_iter().enumerate();
        let trees = trees.map(|(index, pin)| PinnedTreeRef {
            url: format!("{RUNNER_API_PREFIX}/jobs/{}/trees/{index}", job.id),
            nar_hash: pin.nar_hash,
        });
        pinned_trees = trees.collect::<Vec<_>>();
        extra_fetch_hosts = inputs.extra_hosts;
        // Nothing that they fetch stays on the runner's disk, where a change of the secret can't delete it.
        fetch_credentials = inputs.credentials.map(|fetch| fetch.for_runner(None));
    }
    // The job runs since before this is read, and a cache with running trunk jobs is not cleared. So
    // what they save never gets into the cache after a clear.
    cache = ci_runners::remote_cache(&state.db, &job.project_id, &cache).await?;
    let bookmark = job.bookmark.as_deref();
    let repository =
        ci_effects::repository_info(state, &job.project_id, &job.commit_id, bookmark).await?;
    let project_path = project_of_job(&state.db, &job.project_id).await?.path;

    let live = started(job, Some(runner.name.clone()));
    state.runner_hub.set_live(job, live);
    let publishes = job.kind.publishes();
    Ok(ClaimedJob {
        job_id: job.id.to_string(),
        kind,
        project_path,
        project_cache_key: cache,
        commit_id: job.commit_id.clone(),
        target_system: job.target_system.clone(),
        lease_token,
        lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
        source_url: format!("{RUNNER_API_PREFIX}/jobs/{}/source", job.id),
        shelter_origin: Some(state.auth_runtime.origin.clone()),
        pinned_trees,
        extra_fetch_hosts,
        fetch_credentials,
        repository: Some(repository),
        effect,
        allow_cache_publish: publishes,
        read_write_build_cache: publishes,
        limits: JobLimits::default(),
    })
}

/// `GET /api/v1/runner/jobs/{id}/source`
pub async fn handle_source(state: &AppState, headers: HeaderMap, job_id: &str) -> Answer {
    let job = active_lease(&state.db, &headers, job_id).await?.job;
    archive(state, &job.project_id, &job.commit_id, false).await
}

/// `GET /api/v1/runner/jobs/{id}/trees/{idx}`
pub async fn handle_pinned_tree(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    raw_idx: &str,
) -> Answer {
    let job = active_lease(&state.db, &headers, job_id).await?.job;
    // As when the job was claimed, which is what the index refers to. A grant may be gone by now.
    let inputs = ci_shelter_pins::job_inputs(state, &job.project_id, &job.commit_id)
        .await
        .map_err(|error| json_error(StatusCode::FORBIDDEN, "input_denied", format!("{error:#}")))?;
    let index = raw_idx.parse::<usize>().ok();
    let tree = index
        .and_then(|index| inputs.shelter.get(index))
        .ok_or_else(|| {
            json_error(
                StatusCode::NOT_FOUND,
                "tree_not_found",
                "Pinned tree index out of range",
            )
        })?;
    archive(state, &tree.target_project_id, &tree.rev, true).await
}

/// The files of a commit as the runner's `extract_source_tar_gz` reads them: below `source/`. Submodules
/// are left out if `omit_submodules`, as Nix does with those of an input, else the commit is refused.
async fn archive(
    state: &AppState,
    project: &ProjectId,
    commit: &str,
    omit_submodules: bool,
) -> Answer {
    let commit =
        CommitId::try_from_hex(commit).ok_or_else(|| internal("the commit ID is malformed"))?;
    let snapshot = open_snapshot(state, project).await?;
    let archive = snapshot
        .archive(&commit, "source")
        .await
        .map_err(|error| json_error(error.status, error.code, error.message))?;
    if archive.has_submodules && !omit_submodules {
        return Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "submodules",
            ci::NO_SUBMODULES,
        ));
    }
    let gzip = [(header::CONTENT_TYPE, "application/gzip")];
    Ok((gzip, archive.bytes).into_response())
}

/// The outputs that changed since the revision before `job`, or `None` if that has no evaluation.
async fn changes_of(
    state: &AppState,
    job: &Job,
    manifest: &Manifest,
) -> anyhow::Result<Option<Vec<FlakeChange>>> {
    let Some(before) = job.before_commit.as_deref() else {
        // Everything is new on a bookmark that did not exist.
        return Ok(job
            .builds_bookmark()
            .then(|| ci_manifest::compare(&Manifest::default(), manifest)));
    };
    let project = job.project_id.as_str();
    let before = ci_automation::saved_manifest_for_commit(&state.db, project, before).await?;
    Ok(before.map(|before| ci_manifest::compare(&before, manifest)))
}

/// What the runner of `lease` builds of `manifest`.
pub(super) async fn plan(
    state: &AppState,
    lease: &Lease,
    project: &Project,
    manifest: &Manifest,
) -> anyhow::Result<BuildPlan> {
    let job = &lease.job;
    let trusted = ci_runners::is_trusted(&state.db, &lease.runner, &job.project_id).await?;
    let changes = changes_of(state, job, manifest).await?;
    let changes = changes.as_deref();
    let mut plan =
        ci_automation::plan_builds(state, project, job, manifest, changes, trusted).await?;
    if job.builds_bookmark() && changes.is_none() {
        plan.note
            .push_str("The previous revision was not evaluated. Building all local packages.\n");
    }
    Ok(plan)
}

/// `POST /api/v1/runner/jobs/{id}/plan`
pub async fn handle_plan(state: &AppState, headers: HeaderMap, job_id: &str, body: Body) -> Answer {
    let request = active_lease_and_body(&state.db, &headers, job_id, body).await;
    let (lease, req): (_, PlanRequest) = request?;
    let manifest = ci_manifest::parse_manifest(req.manifest_json.as_bytes()).map_err(|error| {
        bad_request(
            "bad_manifest",
            format!("The manifest was rejected: {error:#}"),
        )
    })?;
    let snapshot = open_snapshot(state, &lease.job.project_id).await?;
    let plan = plan(state, &lease, snapshot.project(), &manifest).await;
    json_ok(&plan.map_err(internal)?)
}

/// Keeps the job of `lease` with its runner for another lease time, and notes that it has got the job. Gives
/// whether it still had it.
async fn renew(db: &DatabaseConnection, lease: &Lease) -> Result<bool, DbErr> {
    let renewed = db
        .execute_raw(statement(
            // The reaper may be ending it since `lease` was read.
            "UPDATE sandbox_jobs SET lease_expires_at = ?, lease_confirmed = 1, unconfirmed = 0
             WHERE id = ? AND status = 'running' AND lease_token_hash = ? AND lease_expires_at > ?",
            [
                lease_end().into(),
                lease.job.id.into(),
                lease.hash.as_str().into(),
                now_millis().into(),
            ],
        ))
        .await?;
    Ok(renewed.rows_affected() > 0)
}

/// `POST /api/v1/runner/jobs/{id}/heartbeat`
pub async fn handle_heartbeat(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Answer {
    let request = lease_and_body(&state.db, &headers, job_id, body).await;
    let (lease, req): (_, HeartbeatRequest) = request?;
    state
        .db
        .execute_raw(statement(
            "UPDATE ci_runners
             SET last_seen_at = ?, active_jobs = ?, image_id = COALESCE(?, image_id)
             WHERE id = ?",
            [
                now_millis().into(),
                i64::from(req.active_jobs).into(),
                req.image_id.into(),
                lease.runner.as_str().into(),
            ],
        ))
        .await
        .map_err(internal)?;
    let kept = lease.allowed && renew(&state.db, &lease).await.map_err(internal)?;
    json_ok(&HeartbeatResponse {
        cancelled: !kept,
        lease_ttl_secs: DEFAULT_LEASE_TTL_SECS,
    })
}

/// `POST /api/v1/runner/jobs/{id}/progress`
pub async fn handle_progress(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Answer {
    let request = lease_and_body(&state.db, &headers, job_id, body).await;
    let (lease, req): (_, ProgressRequest) = request?;
    if lease.allowed {
        show_progress(state, &lease, req).await.map_err(internal)?;
    }
    let urgent = urgent_waiting(state, &lease).await;
    json_ok(&ProgressResponse {
        cancelled: !lease.allowed,
        urgent_waiting: urgent.map_err(internal)?,
    })
}

/// Whether the job of `lease` has to end before its next package.
async fn urgent_waiting(state: &AppState, lease: &Lease) -> Result<bool, DbErr> {
    let (db, job) = (&state.db, &lease.job);
    if !job.kind.gives_way() {
        return Ok(false);
    }
    if job.kind == JobKind::Cache && ci_runners::cache_jobs_held(db, &job.project_id).await? {
        return Ok(true);
    }
    urgent_job_waits(db, &lease.runner).await
}

/// Whether a job that people wait for could start on the runner `id` if it had room.
async fn urgent_job_waits(db: &DatabaseConnection, id: &str) -> Result<bool, DbErr> {
    let sql = format!(
        "SELECT 1 FROM ci_runners r JOIN sandbox_jobs j ON {}
         WHERE r.id = ? AND r.active_jobs >= r.concurrency AND {} LIMIT 1",
        ci_runners::takes_job(),
        ci_automation::URGENT
    );
    exists(db, sql, [id.into()]).await
}

/// What a page shows of `job` before it has any output.
pub(super) fn started(job: &Job, runner_name: Option<String>) -> LiveRunState {
    LiveRunState {
        run: CheckRun {
            target_system: Some(job.target_system.clone()),
            runner_name,
            job_id: Some(job.id),
            ..CheckRun::running(String::new())
        },
        graph: None,
    }
}

/// The build graph that a runner sent for `job`, if it is one.
fn remote_graph(job: &Job, json: Option<&str>) -> Option<BuildGraph> {
    BuildGraph::parse_remote(json?)
        .inspect_err(|error| tracing::warn!(job = job.id, "ignoring a build graph: {error:#}"))
        .ok()
}

/// Shows the output so far: live where a page follows it, else in the job's stored log.
async fn show_progress(state: &AppState, lease: &Lease, req: ProgressRequest) -> Result<(), DbErr> {
    let job = &lease.job;
    let live = state.runner_hub.live(job.id);
    let mut log = req.log_reset;
    if let Some(log) = &mut log {
        ci::limit_log(log);
    }
    if live_key(job).is_none() {
        if let Some(log) = log {
            state
                .db
                .execute_raw(statement(
                    "UPDATE sandbox_jobs SET log = ?
                     WHERE id = ? AND status = 'running' AND lease_token_hash = ?",
                    [log.into(), job.id.into(), lease.hash.as_str().into()],
                ))
                .await?;
        }
        return Ok(());
    }
    let graph = remote_graph(job, req.graph_json.as_deref());
    let mut next = match live {
        Some(live) => (*live).clone(),
        // This server started after the job did.
        None => started(job, None),
    };
    if let Some(log) = log {
        next.run.log = log;
    }
    if let Some(graph) = graph {
        next.run.graph = graph.to_json().as_deref().and_then(BuildGraphHead::of);
        next.graph = Some(graph);
    }
    state.runner_hub.set_live(job, next);
    // The job may have ended since the lease was read, and nothing would remove its output again.
    let runs = Lease::running(&state.db, job.id, &lease.hash).await?;
    if runs.is_none() {
        state.runner_hub.finish_live(job);
    }
    Ok(())
}

/// `POST /api/v1/runner/jobs/{id}/complete`
pub async fn handle_complete(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Answer {
    let lease = find_lease(&state.db, &headers, job_id).await?;
    let req: CompleteRequest = read_json_body(body, MAX_COMPLETE_BODY).await?;
    // On a task of its own, so that a lost connection can't stop it halfway. The runner asks again,
    // and then waits for the lock.
    let state = state.clone();
    let completed = tokio::spawn(async move { complete(&state, &lease, req).await }).await;
    completed.map_err(internal)?.map_err(internal)?;
    json_ok(&CompleteResponse { accepted: true })
}

async fn complete(state: &AppState, lease: &Lease, req: CompleteRequest) -> anyhow::Result<()> {
    let id = lease.job.id;
    let lock = {
        let mut completing = state.runner_hub.completing.lock();
        completing.entry(id).or_default().clone()
    };
    let result = {
        let _alone = lock.lock().await;
        complete_alone(state, lease, req).await
    };
    // Unless another request still waits for it.
    let mut completing = state.runner_hub.completing.lock();
    drop(lock);
    if completing
        .get(&id)
        .is_some_and(|lock| Arc::strong_count(lock) == 1)
    {
        completing.remove(&id);
    }
    result
}

async fn complete_alone(
    state: &AppState,
    lease: &Lease,
    req: CompleteRequest,
) -> anyhow::Result<()> {
    let job = &lease.job;
    // It may have changed while this request waited.
    let Some(lease) = Lease::running(&state.db, job.id, &lease.hash).await? else {
        // Already completed by a request whose answer got lost, or given to another runner.
        return record_late_uses(&state.db, lease, &req).await;
    };
    let uses = secret_uses(state, job, &req).await?;
    let withdrawn = "The runner may no longer run this job.";
    if req.status == RunnerJobStatus::Cancelled || !lease.allowed {
        if !lose_job(state, &lease, Loss::Withdrawn, withdrawn, uses).await? {
            // The reaper was faster.
            record_late_uses(&state.db, &lease, &req).await?;
        }
        return Ok(());
    }

    let mut log = req.log_tail.clone();
    if req.status == RunnerJobStatus::Error && req.manifest_json.is_none() {
        // The runner does not know which of the inputs it could not fetch need credentials.
        let inputs = ci_shelter_pins::job_inputs(state, &job.project_id, &job.commit_id).await;
        if let Ok(inputs) = inputs {
            log = format!("{:#}", inputs.explain(anyhow::Error::msg(log)));
        }
    }
    let mut outcome = outcome_of(state, &lease, &req, &mut log)
        .await
        .unwrap_or_else(|error| {
            log.push_str(&format!("\n{error:#}"));
            Outcome::without_manifest(CheckStatus::Error, String::new())
        });
    outcome.log = log;
    outcome.uses = uses.clone();
    outcome.report = req
        .report_json
        .clone()
        .and_then(|json| read_report(json.into_bytes(), &mut outcome.log));
    ci::limit_log(&mut outcome.log);
    let graph = remote_graph(job, req.graph_json.as_deref());
    outcome.build_graph = graph.and_then(|graph| graph.to_json());
    outcome.elapsed_ms = req
        .elapsed_ms
        .and_then(|ms| i32::try_from(ms.clamp(0, i64::from(i32::MAX))).ok());
    let image = req.image_id.clone();
    let image = image.filter(|_| outcome.manifest.is_some());
    if store_end(state, job, Holder::Runner(&lease.hash), outcome, image).await? {
        return Ok(());
    }
    if let Some(lease) = Lease::running(&state.db, job.id, &lease.hash).await?
        && ci_automation::persist(|| {
            lose_job(state, &lease, Loss::Withdrawn, withdrawn, uses.clone())
        })
        .await?
    {
        return Ok(());
    }
    record_late_uses(&state.db, &lease, &req).await
}

/// How long after the end of an effect its runner may still say what it used.
const LATE_USES_MS: i64 = 24 * 3600 * 1000;

/// Adds the uses of an effect to the audit log that its runner reports after the end of its `lease`. They
/// change nothing else, and only the first report counts.
async fn record_late_uses(
    db: &DatabaseConnection,
    lease: &Lease,
    req: &CompleteRequest,
) -> anyhow::Result<()> {
    if lease.job.kind != JobKind::Effect || !knows_uses(req) {
        return Ok(());
    }
    let unknown = "SELECT 1 FROM sandbox_jobs
                   WHERE id = ? AND lease_token_hash = ? AND status <> 'running'
                     AND effect_secrets IS NOT NULL AND finished_at > ?";
    let id = lease.job.id;
    let since = now_millis() - LATE_USES_MS;
    let values = || [id.into(), lease.hash.as_str().into(), since.into()];
    // Most reports are repeated ones, which must not wait for the database's only writer.
    if !exists(db, unknown, values()).await? {
        return Ok(());
    }
    let (hits, signs) = (&req.credential_hits, &req.ssh_signs);
    let uses = ci_effects::secret_uses(db, id, hits, signs, true).await?;
    let txn = write_txn(db).await?;
    if exists(&txn, unknown, values()).await? {
        secrets::record_end(&txn, id, Some(&uses)).await?;
        txn.commit().await?;
    }
    Ok(())
}

/// Whether the report of an effect says what it used. One that did not stop in time doesn't.
fn knows_uses(req: &CompleteRequest) -> bool {
    req.status != RunnerJobStatus::Cancelled
        || req.effect_result.is_some()
        || !(req.credential_hits.is_empty() && req.ssh_signs.is_empty())
}

/// The uses of the project's secrets that the runner reports, `None` if it doesn't know them. An error of the
/// database is one: the runner then reports again.
async fn secret_uses(
    state: &AppState,
    job: &Job,
    req: &CompleteRequest,
) -> Result<Option<Vec<SecretUse>>, DbErr> {
    let mut uses = Vec::new();
    if job.kind == JobKind::Effect {
        if !knows_uses(req) {
            return Ok(None);
        }
        let (hits, signs) = (&req.credential_hits, &req.ssh_signs);
        uses = ci_effects::secret_uses(&state.db, job.id, hits, signs, false).await?;
    }
    if req.credential_hits.is_empty() {
        return Ok(Some(uses));
    }
    // Also of an effect, whose sources the runner fetched if it had to build it first.
    let hits = req.credential_hits.iter();
    let hits = hits.map(|hit| (hit.rule_id.clone(), hit.hits)).collect();
    match secrets::fetch_credentials_for_project(state, &job.project_id).await {
        Ok(credentials) => {
            if let Some(credentials) = credentials {
                uses.extend(secrets::source_fetches(&credentials, &hits));
            }
            Ok(Some(uses))
        }
        Err(error) => match error.downcast::<DbErr>() {
            Ok(error) => Err(error),
            Err(error) => {
                tracing::error!(
                    job = job.id,
                    ?hits,
                    "could not record the use of the project's credentials: {error:#}"
                );
                Ok(Some(uses))
            }
        },
    }
}

/// What the job of `lease` came to, without the log: does with the runner's results what this server does
/// with those of its own jobs.
async fn outcome_of(
    state: &AppState,
    lease: &Lease,
    req: &CompleteRequest,
    log: &mut String,
) -> anyhow::Result<Outcome> {
    let job = &lease.job;
    let mut status = CheckStatus::from(req.status);
    let ended = |status| Outcome::without_manifest(status, String::new());
    if job.kind == JobKind::Effect {
        let result = req.effect_result.as_ref().map(serde_json::to_string);
        return Ok(Outcome {
            result: result.transpose()?,
            ..ended(status)
        });
    }
    if job.kind == JobKind::Scratch {
        if let Some(recorded) = &req.recorded_requests_json {
            ci_scratch::record_requests(&state.db, job.id, recorded).await?;
        }
        return Ok(ended(status));
    }

    let manifest = match &req.manifest_json {
        Some(json) => Some(
            ci_manifest::parse_manifest(json.as_bytes())
                .context("The runner's manifest was rejected")?,
        ),
        // A commit without a flake.
        None => (status == CheckStatus::Passed).then(Manifest::default),
    };
    let Some(mut manifest) = manifest else {
        return Ok(ended(status));
    };
    manifest.set_cost(req.eval_duration_ms, req.eval_peak_rss_bytes);
    let snapshot = open_snapshot(state, &job.project_id)
        .await
        .map_err(|_| anyhow::anyhow!("Could not open the project"))?;
    let project = snapshot.project();
    let uploads = lease.uploads(state);
    match job.kind {
        JobKind::Proposal => {
            if let Some(snapshots) = &req.snapshots_json {
                let packages = manifest.packages();
                let recorded = ci_automation::record_proposal_snapshots(
                    project,
                    &job.commit_id,
                    &packages,
                    snapshots.as_bytes(),
                );
                if let Err(error) = recorded.await {
                    log.push_str(&format!(
                        "\n\nThe packages' closures are not compared: {error:#}"
                    ));
                }
            }
            ci_automation::fail_on_eval_errors(&manifest, &job.target_system, &mut status, log);
            let site = uploaded_site(req, &uploads);
            let site = site.as_ref();
            ci_automation::finish_proposal_job(state, project, job, &manifest, status, site, log)
                .await;
            return Ok(ended(status));
        }
        JobKind::Reproducibility => {
            let nars = uploads.join(RunnerFileKind::ReproNar.as_str());
            let mut results = Vec::with_capacity(req.repro.len());
            for rebuilt in &req.repro {
                let (result, line) =
                    ci_automation::record_rebuild(state, job, &manifest, rebuilt, &nars).await?;
                results.push(result);
                log.push_str(&line);
            }
            // Without a manifest there was no flake, so nothing to rebuild.
            if status == CheckStatus::Passed && req.manifest_json.is_some() {
                status = ci_automation::rebuild_status(&results, log);
            }
            return Ok(ended(status));
        }
        JobKind::Cache => {
            // Without a manifest there was no flake, so nothing to add.
            let mut progress = false;
            if status == CheckStatus::Passed && req.manifest_json.is_some() {
                let published = read_published(&uploads).await?;
                let attempted = &req.attempted;
                progress = ci_cache::finish_cache_job(
                    &state.db, project, job, &manifest, attempted, &published, log,
                )
                .await?;
            }
            return Ok(Outcome {
                progress,
                ..ended(status)
            });
        }
        JobKind::Trunk | JobKind::Deploy => {
            let artifacts = if status == CheckStatus::Passed {
                uploaded_artifacts(state, lease, project, &manifest, req, &uploads).await?
            } else {
                TrunkArtifacts::default()
            };
            status = ci_automation::finish_trunk_job(
                state, project, job, &manifest, status, artifacts, log,
            )
            .await?;
        }
        _ => {
            if status == CheckStatus::Passed
                && ci_manifest::has_eval_error(&manifest, &job.target_system)
            {
                status = CheckStatus::Failed;
            }
        }
    }
    let changes = changes_of(state, job, &manifest).await?;
    Ok(ended(status).with_manifest(&manifest, changes.as_deref())?)
}

/// Stores the end of a job that a runner had, and tells who waits for it. Gives whether `holder` still had
/// it.
async fn store_end(
    state: &AppState,
    job: &Job,
    holder: Holder<'_>,
    outcome: Outcome,
    image: Option<String>,
) -> anyhow::Result<bool> {
    if !ci_automation::store_outcome(state, job, holder, outcome, image).await {
        return Ok(false);
    }
    state.runner_hub.finish_live(job);
    remove_uploads(state, job).await;
    ci_automation::finished(state, job).await;
    // The next effect of the bookmark may have waited for this one.
    state.runner_hub.notify_jobs();
    Ok(true)
}

/// How a runner lost its job.
#[derive(Clone, Copy)]
enum Loss {
    /// Its lease was over at this time.
    Expired(i64),
    /// It may no longer have the job.
    Withdrawn,
    /// It never got the job, as this server failed.
    Unprepared,
}

/// Takes the job of `lease` from its runner, for `reason`: queues it again, or ends it if it ran often
/// enough. A build of a push that a paused runner had to stop always waits again. An expired lease ends only
/// if it has not been renewed since. `uses` are those of secrets that the runner reported. Gives whether the
/// runner still had the job.
async fn lose_job(
    state: &AppState,
    lease: &Lease,
    loss: Loss,
    reason: &str,
    uses: Option<Vec<SecretUse>>,
) -> anyhow::Result<bool> {
    let job = &lease.job;
    let expired = match loss {
        Loss::Expired(at) => Some(at),
        Loss::Withdrawn | Loss::Unprepared => None,
    };
    let withdrawn = matches!(loss, Loss::Withdrawn);
    // Only what a runner started is a try.
    let again = if lease.started_effect() {
        false
    } else if lease.confirmed {
        job.tries() < ci_automation::MAX_ATTEMPTS || (withdrawn && job.builds_bookmark())
    } else {
        withdrawn || lease.unconfirmed + 1 < MAX_UNCONFIRMED
    };
    if !again {
        if let Some(expired) = expired {
            // From here on the runner can't renew it.
            let taken = state
                .db
                .execute_raw(statement(
                    "UPDATE sandbox_jobs SET lease_expires_at = 0
                     WHERE id = ? AND status = 'running' AND lease_token_hash = ?
                       AND lease_expires_at <= ?",
                    [job.id.into(), lease.hash.as_str().into(), expired.into()],
                ))
                .await?;
            if taken.rows_affected() == 0 {
                return Ok(false);
            }
        }
        let log = if lease.started_effect() {
            let sql = "SELECT coalesce(log, '') FROM sandbox_jobs WHERE id = ?";
            let before: Option<String> = scalar(&state.db, sql, [job.id.into()]).await?;
            format!(
                "{}\n{reason} Effects are not run again by themselves.",
                before.unwrap_or_default()
            )
        } else if lease.confirmed {
            format!("{reason} The job ran {} times; not retried.", job.tries())
        } else {
            format!(
                "{reason} No runner started it, {MAX_UNCONFIRMED} times in a row; not tried again."
            )
        };
        let mut outcome = Outcome::without_manifest(CheckStatus::Error, log);
        if uses.is_some() || lease.started_effect() {
            outcome.uses = uses;
        }
        return store_end(state, job, Holder::Lost(&lease.hash), outcome, None).await;
    }
    let txn = write_txn(&state.db).await?;
    let requeued = txn
        .execute_raw(statement(
            "UPDATE sandbox_jobs
             SET status = 'queued', runner_id = NULL, lease_token_hash = NULL,
                 lease_expires_at = NULL, log = NULL, unconfirmed = ?,
                 earlier_attempts = earlier_attempts + (lease_confirmed = 0)
             WHERE id = ? AND status = 'running' AND lease_token_hash = ? AND lease_expires_at <= ?",
            [
                (lease.unconfirmed + i64::from(!lease.confirmed && !withdrawn)).into(),
                job.id.into(),
                lease.hash.as_str().into(),
                expired.unwrap_or(i64::MAX).into(),
            ],
        ))
        .await?;
    if requeued.rows_affected() == 0 {
        return Ok(false);
    }
    if job.kind == JobKind::Effect {
        // A newer push may have replaced it meanwhile.
        ci_effects::supersede_replaced(&txn, &job.project_id).await?;
    }
    let uses = uses.unwrap_or_default();
    secrets::record_uses(&txn, Some(job.id), &job.project_id, &uses).await?;
    txn.commit().await?;
    state.runner_hub.finish_live(job);
    remove_uploads(state, job).await;
    // What this server can't prepare must not go around all idle runners at once.
    if !matches!(loss, Loss::Unprepared) {
        state.runner_hub.notify_jobs();
    }
    Ok(true)
}

/// `POST /api/v1/runner/jobs/{id}/ssh-cert`
///
/// Signs a short-lived OpenSSH user certificate for a job that runs effects: see
/// [`issue_certificate`](crate::server::ci_effects::issue_certificate).
pub async fn handle_ssh_cert(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Answer {
    let request = active_lease_and_body(&state.db, &headers, job_id, body).await;
    let (lease, req): (_, SshCertRequest) = request?;
    let refused = |status, error: String| json_error(status, "ssh_cert_refused", error);
    let trusted = ci_runners::is_trusted(&state.db, &lease.runner, &lease.job.project_id).await;
    if !trusted.map_err(internal)? {
        let error = "This runner may not run effects".to_owned();
        return Err(refused(StatusCode::FORBIDDEN, error));
    }
    let signed = ci_effects::issue_certificate(state, &lease.job, &req.public_key)
        .await
        .map_err(|error| refused(StatusCode::CONFLICT, format!("{error:#}")))?;
    json_ok(&SshCertResponse {
        certificate: signed.certificate_openssh,
        key_id: signed.key_id,
        ca_fingerprint: signed.ca_fingerprint,
        valid_after: signed.valid_after,
        valid_before: signed.valid_before,
    })
}

/// Takes the jobs of the runner `id` whose leases are void from it, for `reason`, apart from effects that it
/// started.
pub(crate) async fn end_leases(state: &AppState, id: &str, reason: &str) -> anyhow::Result<()> {
    let leases = Lease::find_by_statement(statement(
        Lease::select("status = 'running' AND runner_id = ? AND lease_token_hash LIKE ? || '%'"),
        [id.into(), ci_runners::VOID_LEASE.into()],
    ));
    let mut failed = None;
    let leases = leases.all(&state.db).await?;
    for lease in leases.iter().filter(|lease| !lease.started_effect()) {
        // The other jobs have to stop too.
        if let Err(error) = lose_job(state, lease, Loss::Withdrawn, reason, None).await {
            tracing::error!(
                job = lease.job.id,
                "could not take a job from its runner: {error:#}"
            );
            failed = Some(error);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// Ends the live output of jobs that are gone, for example with their project.
async fn sweep_live(state: &AppState) -> anyhow::Result<()> {
    let live: Vec<i64> = state.runner_hub.live.lock().keys().copied().collect();
    for job in live {
        let sql = "SELECT 1 FROM sandbox_jobs WHERE id = ?";
        if !exists(&state.db, sql, [job.into()]).await? {
            state.runner_hub.drop_live(job);
        }
    }
    Ok(())
}

/// Takes the jobs whose lease is over at `now` from their runners. Gives how many.
pub(crate) async fn reap_expired_leases(state: &AppState, now: i64) -> anyhow::Result<usize> {
    let expired = Lease::find_by_statement(statement(
        Lease::select("status = 'running' AND lease_expires_at <= ?"),
        [now.into()],
    ))
    .all(&state.db)
    .await?;
    let mut count = 0;
    for lease in expired {
        // Its results are here, whatever became of the runner since.
        if state.runner_hub.is_completing(lease.job.id) {
            continue;
        }
        let void = lease.hash.starts_with(ci_runners::VOID_LEASE);
        let reason = if void {
            ci_runners::TAKEN_OVER
        } else if lease.confirmed {
            "The runner stopped answering."
        } else {
            "The runner never confirmed that it got this job."
        };
        // Nobody can renew a void lease.
        let loss = if void && !lease.started_effect() {
            Loss::Withdrawn
        } else {
            Loss::Expired(now)
        };
        match lose_job(state, &lease, loss, reason, None).await {
            Ok(lost) => count += usize::from(lost),
            // The next round tries it again.
            Err(error) => tracing::warn!(
                job = lease.job.id,
                "could not take a job from a runner that is gone: {error:#}"
            ),
        }
    }
    Ok(count)
}

/// Ends the queued jobs that nothing can take any more, because the last runner for them was removed, or
/// lost the right to have them. A paused one may come back. Gives how many.
///
/// Builds of a push stay queued for the next runner, since only a push queues them; they hold nothing
/// up meanwhile. An evaluation goes to another system, or away until someone asks for it again.
pub(crate) async fn end_abandoned_jobs(state: &AppState) -> anyhow::Result<usize> {
    ci_effects::release_waiting_pushes(state).await?;
    state.runner_hub.notify_jobs();
    let local = state.ci.is_some();
    let abandoned = format!(
        "{} AND j.kind NOT IN ('trunk', 'deploy')",
        ci_runners::abandoned(local)
    );
    let sql = format!("SELECT {JOB_ROW} FROM sandbox_jobs j WHERE {abandoned}");
    let jobs = Job::find_by_statement(statement(sql, []))
        .all(&state.db)
        .await?;
    let mut count = 0;
    for job in jobs {
        match end_abandoned_job(state, &job, &abandoned).await {
            Ok(ended) => count += usize::from(ended),
            // The next round tries it again.
            Err(error) => tracing::warn!(
                job = job.id,
                "could not end a job that no CI runner can take: {error:#}"
            ),
        }
    }
    Ok(count)
}

/// Ends `job` if the SQL condition `abandoned` still holds for it. Gives whether it did.
async fn end_abandoned_job(state: &AppState, job: &Job, abandoned: &str) -> anyhow::Result<bool> {
    if job.kind == JobKind::Eval {
        return Ok(ci_automation::move_evaluation(state, job, abandoned).await?);
    }
    let log = format!(
        "No CI runner for {} takes this project's jobs any more. Start this again once one does.",
        job.target_system
    );
    let txn = write_txn(&state.db).await?;
    let ended = txn
        .execute_raw(statement(
            format!(
                "UPDATE sandbox_jobs AS j SET status = 'error', effects_ready = 1, log = ?, finished_at = ?,
                     cache_failures = cache_failures + (kind = 'cache')
                 WHERE id = ? AND {abandoned}"
            ),
            [log.into(), now_millis().into(), job.id.into()],
        ))
        .await?;
    if ended.rows_affected() == 0 {
        return Ok(false);
    }
    txn.commit().await?;
    ci_automation::finished(state, job).await;
    Ok(true)
}

/// Spawns the background lease expiry reaper task.
pub(crate) fn spawn_lease_reaper(state: AppState) {
    state.background.clone().spawn(async move {
        if let Err(error) = sweep_uploads(&state).await {
            tracing::warn!("could not delete old uploads of CI runners: {error:#}");
        }
        state.every(
            LEASE_REAP_INTERVAL,
            |state| async move { reap(&state).await },
        );
    });
}

/// One pass of [`spawn_lease_reaper`].
async fn reap(state: &AppState) {
    if let Err(error) = sweep_live(state).await {
        tracing::warn!("could not end the live output of deleted jobs: {error:#}");
    }
    match reap_expired_leases(state, now_millis()).await {
        Ok(n) if n > 0 => {
            tracing::info!(reaped = n, "reaped expired remote CI runner leases");
        }
        Ok(_) => {}
        Err(error) => {
            tracing::warn!("failed to reap expired CI runner leases: {error:#}");
        }
    }
    match end_abandoned_jobs(state).await {
        Ok(0) => {}
        Ok(ended) => tracing::info!(ended, "ended jobs that no CI runner can take"),
        Err(error) => {
            tracing::warn!("failed to end jobs that no CI runner can take: {error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::Answer as _;
    use crate::tests::execute;
    use bytes::Bytes;

    use shelter_proto::runner::ArtifactUploadResponse;
    use treat::axum::http::HeaderValue;

    use crate::server::ci_runner_files::handle_artifacts;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;

    fn auth_headers(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        h
    }

    async fn read_body_bytes(answer: Answer) -> (StatusCode, Bytes) {
        let response = answer.into_response();
        let status = response.status();
        (status, crate::tests::body_bytes(response).await)
    }

    /// A runner of the server for `system`, or of alice's `project`.
    async fn runner(
        f: &ProjectFixture,
        project: Option<&ProjectId>,
        system: &str,
        labels: &[String],
        max_jobs: i64,
    ) -> ci_runners::CreatedCiRunner {
        let owner = project.map_or(ci_runners::SERVER, |_| f.alice.user.id.as_str());
        let systems = [system.to_owned()];
        ci_runners::create_runner(&f.state.db, project, "r", &systems, labels, max_jobs, owner)
            .await
            .unwrap()
    }

    /// The answer to a poll of the runner of `token` that doesn't wait.
    async fn poll(
        state: &AppState,
        token: &str,
        system: &str,
        labels: &[String],
    ) -> (StatusCode, Bytes) {
        let request = PollRequest {
            labels: labels.to_vec(),
            image_id: Some("img-arm".into()),
            version: Some("0.1.0".into()),
            wait_secs: Some(0),
            ..PollRequest::new(vec![system.to_owned()])
        };
        let body = Body::from(serde_json::to_vec(&request).unwrap());
        read_body_bytes(handle_poll(state, auth_headers(token), body).await).await
    }

    /// The job that the runner of `token` gets for `system`.
    async fn claim(f: &ProjectFixture, token: &str, system: &str) -> ClaimedJob {
        let body = poll(&f.state, token, system, &[]).await.ok();
        serde_json::from_slice(&body).unwrap()
    }

    async fn upload(f: &ProjectFixture, job: &ClaimedJob, bundle: Vec<u8>) -> (StatusCode, Bytes) {
        let (headers, body) = (auth_headers(&job.lease_token), Body::from(bundle));
        read_body_bytes(handle_artifacts(&f.state, headers, &job.job_id, body).await).await
    }

    /// The only column of a query for one row.
    async fn scalar<T: sea_orm::TryGetable>(f: &ProjectFixture, sql: &str, value: &str) -> T {
        let row = f
            .state
            .db
            .query_one_raw(statement(sql, [value.into()]))
            .await;
        row.unwrap().unwrap().try_get_by_index(0).unwrap()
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

    /// Pushes a commit of its own `seed` to a new bookmark of the project at `path`; gives its ID.
    async fn pushed_commit(f: &ProjectFixture, path: &str, seed: u8) -> String {
        let mut objects = Objects::new();
        let commit = objects.commit_files(seed, &[], "job", &[("a.txt", "a")]);
        let bookmark = format!("job-{seed}");
        let push = crate::tests::push_request(
            objects.finish(),
            vec![update(&bookmark, None, Some(&commit))],
        );
        let uri = format!("{}/push", crate::tests::project_uri(path));
        let body = prost::Message::encode_to_vec(&push);
        let token = f.alice.bearer();
        crate::tests::send_as(&f.app, "POST", &uri, Some(&token), body)
            .await
            .expect(StatusCode::OK);
        hex::encode(&commit)
    }

    #[tokio::test]
    async fn a_heartbeat_does_not_revive_a_lease_that_the_reaper_ended() {
        let f = ProjectFixture::new("alice/beat").await;
        let (db, project) = (&f.state.db, rows::project_id(&*f.project().await));
        // The heartbeat arrived in time, and then the reaper was faster.
        db.execute_raw(statement(
            "INSERT INTO sandbox_jobs (id, project_id, kind, job_key, commit_id, status, runner_id,
                                       lease_token_hash, lease_expires_at, lease_confirmed)
             VALUES (7, ?, 'effect', 'one', '01', 'running', 'gone', 'hash', 0, 1)",
            [project.as_str().into()],
        ))
        .await
        .unwrap();
        let lease = Lease::running(db, 7, "hash").await.unwrap().unwrap();
        assert!(!renew(db, &lease).await.unwrap());
    }

    #[tokio::test]
    async fn runner_poll_isolates_project_scope_systems_and_labels() {
        let f = ProjectFixture::new("alice/demo").await;
        let project_id = rows::project_id(&*f.project().await);
        crate::tests::create_project(&f.app, "alice/other").await;
        let sql = "SELECT id FROM projects WHERE path = ?";
        let other_project: String = scalar(&f, sql, "alice/other").await;
        let other_project = ProjectId::parse(&other_project).unwrap();

        let commit = pushed_commit(&f, "alice/other", 1).await;
        // Queue a trunk job on `other_project`, which asks for the label `big-ram`.
        ci_runners::set_required_labels(&f.state.db, &other_project, &["big-ram".into()])
            .await
            .unwrap();
        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
             VALUES (?, 'trunk', '1', ?, 'aarch64-linux')",
            [other_project.as_str().into(), commit.into()],
        )
        .await;

        // 1. Project-scoped runner for `alice/demo` must NOT claim `alice/other`'s job
        let arm = "aarch64-linux";
        let big_ram = ["big-ram".to_owned()];
        let scoped = runner(&f, Some(&project_id), arm, &big_ram, 1).await;
        poll(&f.state, &scoped.token, arm, &big_ram)
            .await
            .expect(StatusCode::NO_CONTENT);

        // 2. Instance runner lacking `big-ram` label must NOT claim it
        let inst_small = runner(&f, None, arm, &[], 1).await;
        poll(&f.state, &inst_small.token, arm, &[])
            .await
            .expect(StatusCode::NO_CONTENT);

        // 3. Instance runner with matching system & label claims it
        let inst_big = runner(&f, None, arm, &big_ram, 1).await;
        let bytes = poll(&f.state, &inst_big.token, arm, &big_ram).await.ok();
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
        f.push_new(objs, &[("main", &commit)]).await;
        let commit_hex = hex::encode(commit);
        let project_id = rows::project_id(&*f.project().await);

        let runner = runner(&f, None, "aarch64-linux", &[], 1).await;

        // Queue trunk job for aarch64-linux
        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, bookmark, commit_id, target_system)
             VALUES (?, 'trunk', '1:aarch64-linux', 'main', ?, 'aarch64-linux')",
            [project_id.as_str().into(), commit_hex.as_str().into()],
        )
        .await;

        let claimed = claim(&f, &runner.token, "aarch64-linux").await;

        // Source download returns a valid gzip archive
        let src_bytes = read_body_bytes(
            handle_source(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
            )
            .await,
        )
        .await
        .ok();
        assert!(src_bytes.starts_with(&[0x1f, 0x8b]));

        // Corrupt artifact bundle is rejected with 400
        upload(&f, &claimed, b"not a tar".to_vec())
            .await
            .expect(StatusCode::BAD_REQUEST);

        // Valid NAR bundle is accepted and signed by host
        let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo.drv";
        let out_path = "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-demo";
        let nar = make_valid_nar_bundle(out_path, drv, b"hello-nar-bytes");
        let art_bytes = upload(&f, &claimed, nar).await.ok();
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
            manifest_json: Some(manifest_json),
            elapsed_ms: Some(1234),
            image_id: Some("img-arm".into()),
            ..CompleteRequest::new(RunnerJobStatus::Passed, "built ok\n")
        })
        .unwrap();
        // Idempotent retry succeeds
        for report in 1..=2 {
            println!("report {report}");
            let headers = auth_headers(&claimed.lease_token);
            let body = Body::from(complete_body.clone());
            let answer = handle_complete(&f.state, headers, &claimed.job_id, body).await;
            read_body_bytes(answer).await.ok();
        }

        // The stats of the evaluation came with its manifest
        let sql = "SELECT eval_stats FROM sandbox_jobs WHERE id = ?";
        let eval_stats: Option<String> = scalar(&f, sql, &claimed.job_id).await;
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
    async fn progress_that_comes_late_shows_nothing() {
        let f = ProjectFixture::new("alice/late").await;
        let project = rows::project_id(&*f.project().await);
        let server = ci_runners::SERVER;
        let runner = ci_runners::create_runner(&f.state.db, None, "r", &[], &[], 1, server);
        let runner = runner.await.unwrap().runner.id;
        let db = &f.state.db;
        execute(
            db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, runner_id,
                                       lease_token_hash, lease_expires_at, attempt)
             VALUES (?, 'scratch', 'k', 'c', 'running', ?, 'first', 0, 1)",
            [project.as_str().into(), runner.as_str().into()],
        )
        .await;
        let sql = Lease::select("job_key = 'k'");
        let lease = async || {
            let lease = Lease::find_by_statement(statement(&sql, [])).one(db).await;
            lease.unwrap().unwrap()
        };
        let report = async |lease: &Lease, log: &str| {
            let request = ProgressRequest {
                log_reset: Some(log.into()),
                ..ProgressRequest::default()
            };
            show_progress(&f.state, lease, request).await.unwrap();
        };
        let hub = &f.state.runner_hub;
        let first = lease().await;
        let shown = || Some(hub.live(first.job.id)?.run.log.clone());
        report(&first, "one").await;
        assert_eq!(shown().as_deref(), Some("one"));

        // The next attempt keeps its own output.
        db.execute_unprepared("UPDATE sandbox_jobs SET lease_token_hash = 'second', attempt = 2")
            .await
            .unwrap();
        hub.finish_live(&first.job);
        let second = lease().await;
        report(&second, "two").await;
        report(&first, "late").await;
        assert_eq!(shown().as_deref(), Some("two"));

        db.execute_unprepared("UPDATE sandbox_jobs SET status = 'passed'")
            .await
            .unwrap();
        hub.finish_live(&second.job);
        report(&second, "late").await;
        assert_eq!(shown(), None);
    }

    #[tokio::test]
    async fn runners_evaluate_visited_pages_before_proposal_tips() {
        let f = ProjectFixture::new("alice/order").await;
        let project_id = rows::project_id(&*f.project().await);
        let runner = runner(&f, None, "x86_64-linux", &[], 4).await;
        let mut commits = Vec::new();
        for seed in 1..=3 {
            commits.push(pushed_commit(&f, "alice/order", seed).await);
        }
        let [tip, visit, trunk] = [0, 1, 2].map(|index| commits[index].as_str());
        for (kind, commit, proposal) in [
            ("eval", tip, Some(1)),
            ("eval", visit, None),
            ("trunk", trunk, None),
        ] {
            execute(
                &f.state.db,
                "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, proposal_number)
                 VALUES (?1, ?2, ?3, ?3, ?4)",
                [
                    project_id.as_str().into(),
                    kind.into(),
                    commit.into(),
                    proposal.into(),
                ],
            )
            .await;
        }
        let row = ci_runners::find_by_token(&f.state.db, &runner.token)
            .await
            .unwrap()
            .unwrap();
        for expected in [trunk, visit, tip] {
            let job = try_claim_job(&f.state, &row).await.unwrap().unwrap();
            assert_eq!(job.commit_id, expected);
        }
    }

    #[tokio::test]
    async fn lease_reaper_requeues_once_then_marks_error_and_artifacts_forbidden_on_eval() {
        let f = ProjectFixture::new("alice/reap").await;
        let project_id = rows::project_id(&*f.project().await);
        let runner = runner(&f, None, "x86_64-linux", &[], 1).await;

        let commit = pushed_commit(&f, "alice/reap", 1).await;
        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id)
             VALUES (?, 'eval', 'k1', ?)",
            [project_id.as_str().into(), commit.into()],
        )
        .await;

        // Attempt 1 claim
        let claimed = claim(&f, &runner.token, "x86_64-linux").await;
        assert!(!claimed.allow_cache_publish);

        // Eval job is forbidden from uploading artifacts
        upload(&f, &claimed, vec![])
            .await
            .expect(StatusCode::FORBIDDEN);

        let started = "UPDATE sandbox_jobs SET lease_confirmed = 1";
        execute(&f.state.db, started, []).await;

        // Expire lease in the future -> requeued (attempt 1 < 2)
        let reaped = reap_expired_leases(&f.state, now_millis() + 120_000)
            .await
            .unwrap();
        assert_eq!(reaped, 1);

        // Attempt 2 claim
        claim(&f, &runner.token, "x86_64-linux").await;

        execute(&f.state.db, started, []).await;

        // Expire lease again -> permanently marked `error`
        let reaped2 = reap_expired_leases(&f.state, now_millis() + 240_000)
            .await
            .unwrap();
        assert_eq!(reaped2, 1);

        let sql = "SELECT status FROM sandbox_jobs WHERE id = ?";
        let status: String = scalar(&f, sql, &claimed.job_id).await;
        assert_eq!(status, "error");
    }

    #[tokio::test]
    async fn runner_cannot_spoof_labels_in_poll_request() {
        let f = ProjectFixture::new("alice/spoof").await;
        let project_id = rows::project_id(&*f.project().await);
        // Queue a job of a project that asks for the server-assigned label `effects`.
        ci_runners::set_required_labels(&f.state.db, &project_id, &["effects".into()])
            .await
            .unwrap();
        // This server's own runner has no labels either.
        let systems = ci_runners::eligible_systems(&f.state.db, &project_id, true).await;
        assert!(systems.unwrap().is_empty());
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
                 VALUES (?, 'trunk', '1', '0000000000000000000000000000000000000001', 'x86_64-linux')";
        execute(&f.state.db, sql, [project_id.as_str().into()]).await;

        // Register a runner with NO labels.
        let untrusted = runner(&f, None, "x86_64-linux", &[], 1).await;

        // Runner tries to self-advertise `labels: ["effects"]` in PollRequest.
        let spoofed = ["effects".to_owned()];
        poll(&f.state, &untrusted.token, "x86_64-linux", &spoofed)
            .await
            .expect(StatusCode::NO_CONTENT);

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
        crate::tests::send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/dep-c2")),
            Some(&f.alice.bearer()),
            prost::Message::encode_to_vec(&push_dep),
        )
        .await
        .expect(StatusCode::OK);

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
        f.push_new(web_objs, &[("main", &web_commit)]).await;

        // Make alice/dep-c2 private.
        let mut active = dep_row.into_active_model();
        active.visibility = Set(crate::server::enums::ProjectVisibility::Private);
        active.update(&f.state.db).await.unwrap();

        let runner = runner(&f, None, "x86_64-linux", &[], 1).await;

        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system)
             VALUES (?, 'trunk', 'c2-1', ?, 'x86_64-linux')",
            [web_id.as_str().into(), web_rev.as_str().into()],
        )
        .await;

        let poll = async || poll(&f.state, &runner.token, "x86_64-linux", &[]).await;
        // Without the grant no runner gets the job, and its log doesn't name the project.
        assert_eq!(poll().await.0, StatusCode::NO_CONTENT);
        let sql = "SELECT status, log FROM sandbox_jobs WHERE job_key = 'c2-1'";
        let row = f.state.db.query_one_raw(statement(sql, [])).await;
        let row = row.unwrap().unwrap();
        assert_eq!(row.try_get_by_index::<String>(0).unwrap(), "error");
        assert_eq!(
            row.try_get_by_index::<String>(1).unwrap(),
            crate::server::ci_shelter_pins::PRIVATE_INPUT_DENIED
        );

        let grant = async || {
            crate::server::ci_shelter_pins::grant_input_access(
                &f.state,
                &dep_id,
                &web_id,
                &f.alice.user.id,
            )
            .await
            .unwrap();
        };
        grant().await;
        let sql = "UPDATE sandbox_jobs SET status = 'queued'";
        f.state.db.execute_unprepared(sql).await.unwrap();
        let bytes = poll().await.ok();
        let claimed: ClaimedJob = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claimed.pinned_trees.len(), 1);
        assert_eq!(claimed.pinned_trees[0].nar_hash, hash);

        let tree = async || {
            let headers = auth_headers(&claimed.lease_token);
            let reply = handle_pinned_tree(&f.state, headers, &claimed.job_id, "0").await;
            read_body_bytes(reply).await
        };
        // Revoked while the job runs: 403 input_denied without leaking "dep-c2".
        crate::server::ci_shelter_pins::revoke_input_access(&f.state, &dep_id, &web_id)
            .await
            .unwrap();
        let deny_bytes = tree().await.expect(StatusCode::FORBIDDEN);
        let deny_text = String::from_utf8_lossy(&deny_bytes);
        assert!(!deny_text.contains("dep-c2"), "{deny_text}");

        // With grant: 200 gzip archive.
        grant().await;
        let ok_bytes = tree().await.ok();
        assert!(ok_bytes.starts_with(&[0x1f, 0x8b]));
    }

    #[tokio::test]
    async fn an_attempt_of_an_effect_gets_a_certificate_for_one_key() {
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

        let runner = runner(&f, Some(&project_id), "x86_64-linux", &[], 1).await;
        let commit = pushed_commit(&f, "alice/eff-cert", 1).await;
        let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, bookmark, effect_name)
                 VALUES (?, 'effect', '1:main:deploy', ?, 'x86_64-linux', 'main', 'deploy')";
        execute(
            &f.state.db,
            sql,
            [project_id.as_str().into(), commit.into()],
        )
        .await;

        // A stopping server still answers, but gives out no job.
        let stopping = AppState {
            background: Default::default(),
            ..f.state.clone()
        };
        stopping.background.stop();
        poll(&stopping, &runner.token, "x86_64-linux", &[])
            .await
            .expect(StatusCode::NO_CONTENT);
        let claimed = claim(&f, &runner.token, "x86_64-linux").await;
        assert_eq!(claimed.kind, RunnerJobKind::Effect);

        let request = async |public_key: &str| {
            let request = serde_json::to_vec(&SshCertRequest {
                public_key: public_key.to_owned(),
            });
            let answer = handle_ssh_cert(
                &f.state,
                auth_headers(&claimed.lease_token),
                &claimed.job_id,
                Body::from(request.unwrap()),
            );
            read_body_bytes(answer.await).await
        };
        let keys = [(); 2].map(|()| {
            let key = shelter_effects::agent::EphemeralKey::generate().unwrap();
            key.public_key().unwrap()
        });

        // The runner asks for the same key again if the answer got lost.
        for _ in 0..2 {
            let (status, body) = request(&keys[0]).await;
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
            let cert_resp: SshCertResponse = serde_json::from_slice(&body).unwrap();
            assert!(cert_resp.key_id.contains("alice/eff-cert"));
            // The effect may run for 300 seconds once its closure is in the VM.
            let valid = cert_resp.valid_before - cert_resp.valid_after;
            assert!((300..=900).contains(&valid), "{valid}");
        }

        // Another key gets none in the same attempt.
        let body = request(&keys[1]).await.expect(StatusCode::CONFLICT);
        assert!(String::from_utf8_lossy(&body).contains("ssh_cert_refused"));
    }
}
