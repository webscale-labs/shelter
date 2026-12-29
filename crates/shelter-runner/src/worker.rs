//! Concurrent long-poll worker pool driving any [`SandboxBackend`].

use std::fmt::Write as _;
use std::path::Path;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, ensure};
use shelter_effects::checkout::{NO_FLAKE, has_nix_entrypoint};
use shelter_effects::{PinnedTree, SessionInputs};
use shelter_proto::pins::extract_source_pins;
use shelter_proto::runner::{
    BuildPlan, CacheAttempt, CacheClear, ClaimedJob, CompleteRequest, HeartbeatRequest, PollAnswer,
    PollRequest, ProgressRequest, RUNNER_PROTOCOL, ReproOutcome, ReproOutput, RunnerFileKind,
    RunnerJobKind, RunnerJobStatus, SITE_NAR, ScipBuild, SiteBuild, SiteExport,
    derivation_file_name,
};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{Mutex, Semaphore, watch};

use crate::archive::extract_source_tar_gz;
use crate::backend::{
    CheckOutcome, EvalFailure, SandboxBackend, SandboxSession, failed_fetch_hits,
};
use crate::client::{Retry, RunnerClient, refused_status};
use crate::effect::{run_dry_effects, run_effect_job};

/// How long before the end of its lease a job stops, for clocks that run apart.
const LEASE_MARGIN: Duration = Duration::from_secs(5);
/// How long a cancelled effect may take to say which secrets it used.
const STOP_LIMIT: Duration = Duration::from_secs(10);
/// Between heartbeats while the server does not answer.
const HEARTBEAT_RETRY: Duration = Duration::from_secs(2);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(400);
/// The shortest time between two polls that got nothing, for a server that doesn't hold them open.
const POLL_PAUSE: Duration = Duration::from_secs(5);
/// Before another try to delete caches.
const CLEAR_RETRY: Duration = Duration::from_secs(60);
/// How much of a log goes to the server, which keeps less.
const MAX_LOG_BYTES: usize = 256 << 10;
const MAX_REBUILD_LOG_BYTES: usize = 16 << 10;
const MAX_SCIP_ERROR_BYTES: usize = 1 << 10;
const MAX_SITE_ERROR_BYTES: usize = 1 << 10;

/// Configuration for [`WorkerPool`].
#[derive(Clone, Debug)]
pub struct WorkerConfig {
    pub labels: Vec<String>,
    pub concurrency: u32,
    pub poll_wait_secs: u64,
}

/// Manages polling, concurrency slots, heartbeats, progress streaming, and job completion.
pub struct WorkerPool<B: SandboxBackend + 'static> {
    client: RunnerClient,
    backend: Arc<B>,
    config: WorkerConfig,
    active_jobs: Arc<AtomicU32>,
    slots: Arc<Semaphore>,
    /// Held while the caches are brought below their limits.
    collecting: Arc<Mutex<()>>,
    clears: Arc<Mutex<Clears>>,
}

/// The caches that the server asked to delete.
#[derive(Default)]
struct Clears {
    /// Deleted, which the server doesn't know yet.
    done: Vec<CacheClear>,
    running: Vec<CacheClear>,
}

/// Deletes the caches that `clear` covers. A job that uses one holds it up, but not other jobs.
async fn clear_caches<B: SandboxBackend + 'static>(
    backend: Arc<B>,
    clears: Arc<Mutex<Clears>>,
    clear: CacheClear,
) {
    let cleared = tokio::task::spawn_blocking({
        let clear = clear.clone();
        move || backend.clear_caches(&clear)
    });
    let cleared = cleared.await.map_err(anyhow::Error::from).flatten();
    if let Err(error) = &cleared {
        tracing::warn!(project = %clear.project, "could not delete a cleared build cache: {error:#}");
        // Until then the server doesn't ask again.
        tokio::time::sleep(CLEAR_RETRY).await;
    } else {
        tracing::info!(project = %clear.project, "deleted a cleared build cache");
    }
    let mut clears = clears.lock().await;
    clears.running.retain(|running| *running != clear);
    if cleared.is_ok() {
        clears.done.push(clear);
    }
}

/// Brings the caches below their limits. Other jobs may run: what they use stays, or is fetched again.
async fn collect_caches<B: SandboxBackend + 'static>(backend: &Arc<B>, collecting: &Mutex<()>) {
    let _alone = collecting.lock().await;
    let backend = backend.clone();
    let collected = tokio::task::spawn_blocking(move || backend.collect_caches()).await;
    if let Err(error) = collected.map_err(anyhow::Error::from).flatten() {
        tracing::warn!("could not bring the caches below their limits: {error:#}");
    }
}

impl<B: SandboxBackend + 'static> WorkerPool<B> {
    pub fn new(client: RunnerClient, backend: Arc<B>, config: WorkerConfig) -> Self {
        let concurrency = config.concurrency.clamp(1, 64);
        Self {
            client,
            backend,
            config: WorkerConfig {
                concurrency,
                ..config
            },
            active_jobs: Arc::new(AtomicU32::new(0)),
            slots: Arc::new(Semaphore::new(concurrency as usize)),
            collecting: Arc::default(),
            clears: Arc::default(),
        }
    }

    /// Runs the long-poll loop until `shutdown` fires, then waits for in-flight jobs to drain.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        let mut handles = Vec::new();
        // Another image or lower limits may have left something to remove.
        collect_caches(&self.backend, &self.collecting).await;

        loop {
            if *shutdown.borrow() {
                break;
            }
            // Wait for at least one free concurrency slot (or shutdown).
            let permit = tokio::select! {
                _ = shutdown.changed() => break,
                acquired = self.slots.clone().acquire_owned() => match acquired {
                    Ok(p) => p,
                    Err(_) => break,
                }
            };

            let (cleared, clearing) = {
                let clears = self.clears.lock().await;
                (clears.done.clone(), clears.running.clone())
            };
            let req = PollRequest {
                protocol: RUNNER_PROTOCOL,
                systems: vec![self.backend.system().to_owned()],
                labels: self.config.labels.clone(),
                image_id: Some(self.backend.image_id().to_owned()),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                active_jobs: self.active_jobs.load(Ordering::Relaxed),
                max_jobs: self.config.concurrency,
                wait_secs: Some(self.config.poll_wait_secs),
                cleared,
                clearing,
            };

            let polled = Instant::now();
            let poll_res = tokio::select! {
                _ = shutdown.changed() => {
                    drop(permit);
                    break;
                }
                res = self.client.poll(&req) => res,
            };
            if poll_res.is_ok() {
                backoff = Duration::from_secs(1);
                let mut clears = self.clears.lock().await;
                clears.done.retain(|clear| !req.cleared.contains(clear));
            }

            match poll_res {
                Ok(Some(PollAnswer::ClearCaches { clears })) => {
                    drop(permit);
                    self.clears.lock().await.running.extend_from_slice(&clears);
                    for clear in clears {
                        let (backend, clears) = (self.backend.clone(), self.clears.clone());
                        tokio::spawn(clear_caches(backend, clears, clear));
                    }
                }
                Ok(Some(PollAnswer::Job(job))) => {
                    tracing::info!(
                        job_id = %job.job_id,
                        kind = ?job.kind,
                        project = %job.project_path,
                        system = %job.target_system,
                        commit = %job.commit_id,
                        "claimed CI job"
                    );
                    let client = self.client.clone();
                    let backend = self.backend.clone();
                    let active = self.active_jobs.clone();
                    let collecting = self.collecting.clone();
                    active.fetch_add(1, Ordering::Relaxed);
                    handles.push(tokio::spawn(async move {
                        let _permit = permit;
                        execute_job(&client, &backend, &active, *job).await;
                        active.fetch_sub(1, Ordering::Relaxed);
                        collect_caches(&backend, &collecting).await;
                    }));
                    handles.retain(|h: &tokio::task::JoinHandle<()>| !h.is_finished());
                }
                Ok(None) => {
                    drop(permit);
                    let window = Duration::from_secs(self.config.poll_wait_secs).min(POLL_PAUSE);
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(window.saturating_sub(polled.elapsed())) => {}
                    }
                }
                Err(err) => {
                    drop(permit);
                    // The whole error: it has the server's reason to refuse the runner.
                    tracing::warn!(
                        retry_secs = backoff.as_secs(),
                        "poll failed; backing off: {err:#}"
                    );
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = tokio::time::sleep(backoff) => {}
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                }
            }
        }

        tracing::info!(
            in_flight = handles.len(),
            "shutting down runner; waiting for in-flight jobs"
        );
        for handle in handles {
            let _ = handle.await;
        }
    }
}

/// Why a job must stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lost {
    /// The server says so, and wants to know when it has.
    Cancelled,
    /// The server gave the job up, or does not answer, so it will.
    Gone,
}

/// The output of a job so far.
#[derive(Clone, Default)]
struct Progress {
    log: String,
    graph_json: Option<String>,
}

/// Runs one claimed job end-to-end and submits `/complete`. A job whose lease is lost stops at once: the
/// server may have given it to another runner.
pub async fn execute_job<B: SandboxBackend + 'static>(
    client: &RunnerClient,
    backend: &Arc<B>,
    active_jobs: &Arc<AtomicU32>,
    job: ClaimedJob,
) {
    let started = Instant::now();
    let job = &job;
    // Before anything else: until the server knows that the job arrived, it may give it to another runner,
    // also an effect.
    match confirm(client, backend.as_ref(), active_jobs, job, started).await {
        None => {}
        Some(lost) => {
            tracing::info!(job_id = %job.job_id, ?lost, "the job was taken back before it started");
            if lost == Lost::Cancelled {
                submit(client, job, cancelled()).await;
            }
            return;
        }
    }
    let (progress, updates) = watch::channel(Progress::default());
    let mut lost = pin!(keep_lease(
        client,
        backend.as_ref(),
        active_jobs,
        job,
        started
    ));
    let (stop, stopped) = watch::channel(false);
    let mut run = Box::pin(run_job(client, backend.as_ref(), job, &progress, &stopped));
    // The progress ends with the job, so that none of it arrives after the result.
    let ended = tokio::select! {
        lost = &mut lost => Err(lost),
        lost = send_progress(client, job, updates) => Err(lost),
        ended = &mut run => Ok(ended),
    };
    let mut used = None;
    if ended.is_err() && job.kind == RunnerJobKind::Effect {
        stop.send_replace(true);
        used = tokio::time::timeout(STOP_LIMIT, &mut run).await.ok();
    }
    // Stops the VM, if it still runs.
    drop(run);
    let request = match ended {
        Ok(request) => request,
        Err(lost) => {
            tracing::info!(job_id = %job.job_id, ?lost, "the server took the job back; stopped it");
            let mut request = cancelled();
            if let Some(used) = used {
                // For the audit log, which takes them also when the lease is over.
                request.effect_result = used.effect_result;
                request.credential_hits = used.credential_hits;
                request.ssh_signs = used.ssh_signs;
            } else if lost == Lost::Gone {
                return;
            }
            request
        }
    };
    let is_cancelled = request.status == RunnerJobStatus::Cancelled;
    let request = CompleteRequest {
        elapsed_ms: Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)),
        image_id: Some(backend.image_id().to_owned()),
        ..request
    };
    if is_cancelled {
        // The lease ends by itself if this does not arrive.
        submit(client, job, request).await;
        return;
    }
    let late = (job.kind == RunnerJobKind::Effect).then(|| CompleteRequest {
        // That there is one says that the uses are all.
        effect_result: Some(request.effect_result.clone().unwrap_or_default()),
        credential_hits: request.credential_hits.clone(),
        ssh_signs: request.ssh_signs.clone(),
        ..cancelled()
    });
    tokio::select! {
        () = submit(client, job, request) => {}
        _ = &mut lost => {
            // Also after the server took the result, but before its answer was here.
            tracing::info!(job_id = %job.job_id, "the job's lease ended");
            if let Some(late) = late {
                submit(client, job, late).await;
            }
        }
    }
}

/// The result of a job that the server cancelled.
fn cancelled() -> CompleteRequest {
    CompleteRequest::new(RunnerJobStatus::Cancelled, "The server cancelled the job.")
}

fn heartbeat_of(backend: &dyn SandboxBackend, active_jobs: &AtomicU32) -> HeartbeatRequest {
    HeartbeatRequest {
        active_jobs: active_jobs.load(Ordering::Relaxed),
        image_id: Some(backend.image_id().to_owned()),
    }
}

/// Tells the server that the job arrived. Gives why it must not start, if so.
async fn confirm(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    active_jobs: &AtomicU32,
    job: &ClaimedJob,
    claimed: Instant,
) -> Option<Lost> {
    let end = claimed + lease_time(job);
    let request = heartbeat_of(backend, active_jobs);
    loop {
        let heartbeat = client.heartbeat(&job.job_id, &job.lease_token, &request);
        match tokio::time::timeout_at(end.into(), heartbeat).await {
            Ok(Ok(answer)) => return answer.cancelled.then_some(Lost::Cancelled),
            Ok(Err(error)) if is_gone(&error) => return Some(Lost::Gone),
            Ok(Err(error)) => {
                tracing::warn!(job_id = %job.job_id, "could not confirm a job: {error:#}");
                tokio::time::sleep(HEARTBEAT_RETRY).await;
            }
            Err(_) => return Some(Lost::Gone),
        }
    }
}

/// How long a job may go on after the last heartbeat that the server answered.
fn lease_time(job: &ClaimedJob) -> Duration {
    Duration::from_secs(job.lease_ttl_secs).max(LEASE_MARGIN * 2) - LEASE_MARGIN
}

/// Reports the end of a job, again and again until the server takes it: the caller stops this when the lease
/// is over. If the server refuses the result itself, the job still ends, as an error that says why.
async fn submit(client: &RunnerClient, job: &ClaimedJob, mut request: CompleteRequest) {
    let mut refused = false;
    let mut retry = Retry::new();
    loop {
        let error = match client.complete(job, &request).await {
            Ok(_) => {
                tracing::info!(
                    job_id = %job.job_id,
                    status = ?request.status,
                    elapsed_ms = ?request.elapsed_ms,
                    "job completed"
                );
                return;
            }
            Err(error) => error,
        };
        if is_gone(&error) {
            tracing::warn!(job_id = %job.job_id, "the job's lease is over: {error:#}");
            return;
        }
        let Err(error) = retry.after(error).await else {
            continue;
        };
        tracing::error!(job_id = %job.job_id, "could not submit a job's result: {error:#}");
        if refused || request.status == RunnerJobStatus::Cancelled {
            return;
        }
        refused = true;
        retry = Retry::new();
        let log = format!("The server did not take the result of this job: {error:#}");
        request = CompleteRequest {
            effect_result: request.effect_result,
            credential_hits: request.credential_hits,
            ssh_signs: request.ssh_signs,
            elapsed_ms: request.elapsed_ms,
            ..CompleteRequest::new(RunnerJobStatus::Error, log)
        };
    }
}

/// Whether `error` is the server saying that the job is no longer this runner's.
fn is_gone(error: &anyhow::Error) -> bool {
    matches!(
        refused_status(error).map(|status| status.as_u16()),
        Some(401 | 404 | 409)
    )
}

/// Renews the lease until it is lost. The server counts from when a heartbeat arrives, so counting from
/// when it was sent gives the job up in time, before another runner can have it.
async fn keep_lease(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    active_jobs: &AtomicU32,
    job: &ClaimedJob,
    claimed: Instant,
) -> Lost {
    let ttl = lease_time(job);
    let interval = ttl / 4;
    let mut renewed = claimed;
    let mut wait = interval;
    loop {
        tokio::time::sleep(wait).await;
        let sent = Instant::now();
        let request = heartbeat_of(backend, active_jobs);
        let heartbeat = client.heartbeat(&job.job_id, &job.lease_token, &request);
        match tokio::time::timeout_at((renewed + ttl).into(), heartbeat).await {
            Ok(Ok(answer)) if answer.cancelled => return Lost::Cancelled,
            Ok(Ok(_)) => {
                renewed = sent;
                wait = interval;
            }
            Ok(Err(error)) if is_gone(&error) => return Lost::Gone,
            Ok(Err(error)) => {
                tracing::warn!(job_id = %job.job_id, "heartbeat failed: {error:#}");
                wait = HEARTBEAT_RETRY;
            }
            Err(_) => return Lost::Gone,
        }
    }
}

/// Sends the output as it changes, until the server cancels the job.
async fn send_progress(
    client: &RunnerClient,
    job: &ClaimedJob,
    mut updates: watch::Receiver<Progress>,
) -> Lost {
    while updates.changed().await.is_ok() {
        let Progress { log, graph_json } = updates.borrow_and_update().clone();
        let request = ProgressRequest {
            log_reset: Some(log),
            graph_json,
        };
        let sent = client.progress(&job.job_id, &job.lease_token, &request);
        match sent.await {
            Ok(answer) if answer.cancelled => return Lost::Cancelled,
            Err(error) if is_gone(&error) => return Lost::Gone,
            // The result has the whole output.
            _ => {}
        }
        tokio::time::sleep(PROGRESS_THROTTLE).await;
    }
    std::future::pending().await
}

/// A job that could not run.
fn failed(error: &anyhow::Error) -> CompleteRequest {
    tracing::warn!("job execution error: {error:#}");
    CompleteRequest::new(RunnerJobStatus::Error, format!("{error:#}"))
}

/// Runs `job` to its end and gives what to report.
async fn run_job(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    job: &ClaimedJob,
    progress: &watch::Sender<Progress>,
    stop: &watch::Receiver<bool>,
) -> CompleteRequest {
    let staged = job
        .effect
        .as_ref()
        .is_some_and(|effect| effect.closure_staged);
    let ran = if staged && job.kind == RunnerJobKind::Effect {
        run_effect_job(client, backend, job, None, stop).await
    } else {
        run_in_session(client, backend, job, progress, stop).await
    };
    let mut request = ran.unwrap_or_else(|error| failed(&error));
    keep_end(&mut request.log_tail, MAX_LOG_BYTES);
    request
}

/// Shortens `text` to its last `max` bytes: the end of a log says most.
fn keep_end(text: &mut String, max: usize) {
    let start = text.ceil_char_boundary(text.len().saturating_sub(max));
    text.drain(..start);
}

/// Runs a job that needs a VM with its commit.
async fn run_in_session(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    job: &ClaimedJob,
    progress: &watch::Sender<Progress>,
    stop: &watch::Receiver<bool>,
) -> anyhow::Result<CompleteRequest> {
    let temp = tempfile::Builder::new()
        .prefix("job-")
        .tempdir_in(backend.scratch_dir())
        .context("create the job's directory")?;
    let source_dir = temp.path().join("source");
    let archive = client.download_source(job).await?;
    extract(archive, &source_dir).await?;
    if !has_nix_entrypoint(&source_dir)? {
        // The server knows what a commit without a manifest means.
        return Ok(CompleteRequest::new(RunnerJobStatus::Passed, NO_FLAKE));
    }
    progress.send_replace(Progress {
        log: "Preparing locked dependencies…".to_owned(),
        graph_json: None,
    });

    let pins = tokio::task::spawn_blocking({
        let (source, hosts) = (source_dir.clone(), job.extra_fetch_hosts.clone());
        let origin = job.shelter_origin.clone();
        move || extract_source_pins(&source, origin.as_deref(), &hosts)
    })
    .await??;
    let mut pinned_trees = Vec::with_capacity(job.pinned_trees.len());
    for (index, tree) in job.pinned_trees.iter().enumerate() {
        let path = temp.path().join(format!("pinned-tree-{index}"));
        extract(client.download_pinned_tree(job, tree).await?, &path).await?;
        pinned_trees.push(PinnedTree {
            path,
            nar_hash: tree.nar_hash.clone(),
        });
    }
    let session = backend
        .start(SessionInputs {
            source: &source_dir,
            pins: &pins,
            pinned_trees,
            extra_fetch_hosts: &job.extra_fetch_hosts,
            fetch_credentials: job.fetch_credentials.as_ref(),
            cache: &job.project_cache_key,
            saves_builds: job.read_write_build_cache,
        })
        .await;
    // Nix doesn't say why such an input is missing.
    let unsupported = pins.unsupported.iter();
    let unsupported: String = unsupported
        .map(|input| format!("Shelter CI: {input}\n"))
        .collect();
    let session = match session {
        Ok(session) => session,
        Err(error) => {
            let mut request = failed(&error);
            // A failed fetch used the project's credentials too.
            request.credential_hits = failed_fetch_hits(&error);
            if let Some(credentials) = &job.fetch_credentials
                && request.credential_hits.iter().any(|hit| hit.hits > 0)
            {
                // A host may answer with the credential that it refused.
                let values = credentials.rules.iter().map(|rule| rule.value.as_str());
                request.log_tail = shelter_effects::mask_fetch_error(&request.log_tail, values);
            }
            request.log_tail.insert_str(0, &unsupported);
            return Ok(request);
        }
    };
    let run = Run {
        client,
        backend,
        session: session.as_ref(),
        job,
        files: temp.path(),
        progress,
        stop,
    };
    let mut request = run.run().await.unwrap_or_else(|error| failed(&error));
    request
        .credential_hits
        .extend(session.fetch_credential_hits());
    session.close().await;
    request.log_tail.insert_str(0, &unsupported);
    Ok(request)
}

async fn extract(archive: Vec<u8>, target: &Path) -> anyhow::Result<()> {
    let target = target.to_owned();
    tokio::task::spawn_blocking(move || extract_source_tar_gz(&archive, &target)).await?
}

/// A job in the VM of its commit.
struct Run<'a> {
    client: &'a RunnerClient,
    backend: &'a dyn SandboxBackend,
    session: &'a dyn SandboxSession,
    job: &'a ClaimedJob,
    /// For files on their way to the server.
    files: &'a Path,
    progress: &'a watch::Sender<Progress>,
    stop: &'a watch::Receiver<bool>,
}

impl From<EvalFailure> for CompleteRequest {
    fn from(failure: EvalFailure) -> Self {
        Self::new(failure.status, failure.message)
    }
}

impl Run<'_> {
    async fn run(&self) -> anyhow::Result<CompleteRequest> {
        if let Some(repository) = &self.job.repository {
            self.session.set_repository(repository).await?;
        }
        match self.job.kind {
            RunnerJobKind::Eval => {
                let evaluated = self.evaluate().await?;
                Ok(evaluated.map_or_else(CompleteRequest::from, |(_, request)| request))
            }
            RunnerJobKind::Trunk => self.trunk().await,
            RunnerJobKind::ProposalCheck => self.proposal().await,
            RunnerJobKind::Scratch => self.scratch().await,
            RunnerJobKind::Reproducibility => self.reproducibility().await,
            RunnerJobKind::Cache => self.fill_cache().await,
            RunnerJobKind::Effect => {
                run_effect_job(
                    self.client,
                    self.backend,
                    self.job,
                    Some(self.session),
                    self.stop,
                )
                .await
            }
        }
    }

    fn show(&self, log: &str) {
        self.progress.send_replace(Progress {
            log: log.to_owned(),
            graph_json: None,
        });
    }

    /// The manifest of the commit, and the request that reports it.
    async fn evaluate(&self) -> anyhow::Result<Result<(String, CompleteRequest), EvalFailure>> {
        let output = match self.session.evaluate().await {
            Ok(output) => output,
            Err(failure) => return Ok(Err(failure)),
        };
        let manifest =
            String::from_utf8(output.manifest).context("the manifest is not valid UTF-8")?;
        let request = CompleteRequest {
            manifest_json: Some(manifest.clone()),
            eval_duration_ms: output.duration_ms,
            eval_peak_rss_bytes: output.peak_rss_bytes,
            ..CompleteRequest::new(RunnerJobStatus::Passed, output.diagnostics)
        };
        Ok(Ok((manifest, request)))
    }

    /// Evaluates the commit and asks the server what to build of it.
    async fn evaluate_and_plan(
        &self,
    ) -> anyhow::Result<Result<(BuildPlan, CompleteRequest), EvalFailure>> {
        Ok(match self.evaluate().await? {
            Ok((manifest, request)) => Ok((self.client.plan(self.job, &manifest).await?, request)),
            Err(failure) => Err(failure),
        })
    }

    /// Builds `packages` and runs the checks, showing their output after `before`.
    async fn check(
        &self,
        packages: &[String],
        package_limit: Option<Duration>,
        before: &str,
    ) -> CheckOutcome {
        let packages: Vec<&str> = packages.iter().map(String::as_str).collect();
        let mut show = |log: &str, graph: Option<&str>| {
            self.progress.send_replace(Progress {
                log: format!("{before}{log}"),
                graph_json: graph.map(str::to_owned),
            });
        };
        self.session
            .check_streaming(&packages, package_limit, &mut show)
            .await
    }

    async fn proposal(&self) -> anyhow::Result<CompleteRequest> {
        // The server fails the check for an output in the manifest that doesn't evaluate.
        let (plan, request, failure) = match self.evaluate_and_plan().await? {
            Ok((plan, request)) => (plan, request, None),
            Err(failure) => (
                BuildPlan::default(),
                CompleteRequest::new(RunnerJobStatus::Error, String::new()),
                Some(failure),
            ),
        };
        let limit = Duration::from_secs(self.job.limits.proposal_build_secs);
        let check = self.check(&plan.packages, Some(limit), "").await;
        let mut log = check.log;
        if !plan.note.is_empty() {
            let _ = write!(log, "\n\n{}", plan.note);
        }
        let mut snapshots_json = None;
        if !plan.packages.is_empty()
            && matches!(
                check.status,
                RunnerJobStatus::Passed | RunnerJobStatus::Failed
            )
        {
            let packages: Vec<&str> = plan.packages.iter().map(String::as_str).collect();
            match self.session.snapshots(&packages).await {
                Ok(json) => snapshots_json = Some(json),
                Err(error) => {
                    let _ = write!(
                        log,
                        "\n\nThe packages' closures are not compared: {error:#}"
                    );
                }
            }
        }
        let mut status = check.status;
        if let Some(failure) = failure
            && status == RunnerJobStatus::Passed
        {
            // Nobody knows then whether trunk could be built.
            status = failure.status;
            let _ = write!(log, "\n\nThe checks passed, but: {}", failure.message);
        }
        let mut site = None;
        if let Some(build) = &plan.site
            && status == RunnerJobStatus::Passed
        {
            site = Some(self.site(build).await);
        }
        Ok(CompleteRequest {
            status,
            site,
            log_tail: log,
            report_json: check.report_json,
            graph_json: check.graph_json,
            snapshots_json,
            ..request
        })
    }

    async fn scratch(&self) -> anyhow::Result<CompleteRequest> {
        let check = self.check(&[], None, "").await;
        let mut request = CompleteRequest {
            report_json: check.report_json,
            graph_json: check.graph_json,
            ..CompleteRequest::new(check.status, check.log)
        };
        let Some(template) = &self.job.effect else {
            return Ok(request);
        };
        if request.status != RunnerJobStatus::Passed {
            return Ok(request);
        }
        if !request.log_tail.is_empty() && !request.log_tail.ends_with('\n') {
            request.log_tail.push('\n');
        }
        let ran = run_dry_effects(self.client, self.backend, self.job, self.session, template);
        match ran.await {
            Ok(report) => {
                request.status = report.status;
                request.log_tail.push_str(&report.log);
                request.recorded_requests_json = Some(serde_json::to_string(&report.recorded)?);
            }
            Err(error) => {
                request.status = RunnerJobStatus::Error;
                let _ = write!(request.log_tail, "The dry run did not start: {error:#}");
            }
        }
        Ok(request)
    }

    async fn trunk(&self) -> anyhow::Result<CompleteRequest> {
        let (plan, mut request) = match self.evaluate_and_plan().await? {
            Ok(planned) => planned,
            Err(failure) => {
                let mut request = CompleteRequest::from(failure);
                if request.status != RunnerJobStatus::TimedOut {
                    request.log_tail.push_str("\n\nChecks:\n");
                    let check = self.check(&[], None, &request.log_tail).await;
                    request.log_tail.push_str(&check.log);
                    request.graph_json = check.graph_json;
                }
                return Ok(request);
            }
        };
        let log = &mut request.log_tail;
        log.push_str(&plan.note);
        let _ = writeln!(
            log,
            "Building {} changed {} derivation(s) and running flake checks.",
            plan.packages.len(),
            self.job.target_system
        );
        let check = self.check(&plan.packages, None, log).await;
        log.push_str(&check.log);
        request.status = check.status;
        request.report_json = check.report_json;
        request.graph_json = check.graph_json;
        if request.status != RunnerJobStatus::Passed {
            return Ok(request);
        }

        if self.job.allow_cache_publish && !plan.packages.is_empty() {
            let packages: Vec<&str> = plan.packages.iter().map(String::as_str).collect();
            let _ = self.publish(&packages, log).await;
            self.show(log);
        }
        let limit = Duration::from_secs(self.job.limits.optional_build_secs);
        for shell in &plan.dev_shells {
            // One export each: a shell whose closure is too large must not cost the packages theirs.
            match self.session.build(shell, limit).await {
                Ok(()) => {
                    let _ = self.publish(&[shell], log).await;
                }
                Err(error) => {
                    let _ = writeln!(log, "\nThe default dev shell is not cached:\n{error:#}");
                }
            }
            self.show(log);
        }
        for build in &plan.scip {
            if let Err(error) = self.index(build).await {
                let mut error = format!("{error:#}");
                error.truncate(error.floor_char_boundary(MAX_SCIP_ERROR_BYTES));
                request.scip_errors.insert(build.name.clone(), error);
            }
        }
        for effect in &plan.effects {
            let name = derivation_file_name(effect).context("an effect has a bad derivation")?;
            let file = self.files.join("effect.tar");
            if let Err(error) = self.session.export_effect(effect, &file).await {
                // Its push would deploy nothing, which nobody may take for a passed build.
                let _ = writeln!(log, "\nThe inputs of an effect do not build:\n{error:#}");
                request.status = RunnerJobStatus::Failed;
                break;
            }
            let kind = RunnerFileKind::EffectClosure;
            self.client.upload_file(self.job, kind, name, &file).await?;
            tokio::fs::remove_file(&file).await?;
        }
        if let Some(site) = &plan.site
            && request.status == RunnerJobStatus::Passed
        {
            request.site = Some(self.site(site).await);
        }
        Ok(request)
    }

    /// Uploads the project's site. The build passed, so a failure is only reported.
    async fn site(&self, site: &SiteBuild) -> SiteExport {
        let file = self.files.join(SITE_NAR);
        let mut export = self.session.export_site(site, &file).await;
        if let SiteExport::Sent { .. } = export {
            let kind = RunnerFileKind::SiteNar;
            let sent = self.client.upload_file(self.job, kind, SITE_NAR, &file);
            if let Err(error) = sent.await {
                let error = format!("{error:#}");
                export = SiteExport::Failed { error };
            }
        }
        if let SiteExport::Failed { error } = &mut export {
            keep_end(error, MAX_SITE_ERROR_BYTES);
        }
        export
    }

    /// Sends `packages` and their closures to the project's binary cache. The build passed, so a failure
    /// is logged; the error is for who needs it.
    async fn publish(&self, packages: &[&str], log: &mut String) -> anyhow::Result<()> {
        let file = self.files.join("export.tar");
        let sent = async {
            let mut writer = tokio::fs::File::create(&file).await?;
            self.session.export_nars(packages, &mut writer).await?;
            writer.flush().await?;
            let answer = self.client.upload_artifacts(self.job, &file).await?;
            tokio::fs::remove_file(&file).await?;
            anyhow::Ok(answer)
        };
        match sent.await {
            Ok(answer) => {
                log.push_str(&answer.log);
                ensure!(answer.published > 0, "{}", answer.log.trim());
                Ok(())
            }
            Err(error) => {
                let _ = writeln!(log, "\nNix binary cache: artifact upload failed: {error:#}");
                Err(error.context("It could not be exported"))
            }
        }
    }

    async fn index(&self, build: &ScipBuild) -> anyhow::Result<()> {
        let file = self.files.join("index.scip");
        self.session.build_scip(build, &file).await?;
        let kind = RunnerFileKind::Scip;
        self.client
            .upload_file(self.job, kind, &build.name, &file)
            .await?;
        tokio::fs::remove_file(&file).await?;
        Ok(())
    }

    /// Whether a cache or reproducibility job ends before the package at `index` of `plan`, which `log`
    /// then says: its time is up, or jobs that people wait for have no other place than this one's. If not,
    /// shows that this package is next.
    async fn ends_before(
        &self,
        plan: &BuildPlan,
        index: usize,
        started: Instant,
        log: &mut String,
    ) -> bool {
        let limits = &self.job.limits;
        let (limit, doing, others) = match self.job.kind {
            RunnerJobKind::Cache => (limits.cache_total_secs, "Adding", "Other work goes first"),
            _ => (limits.rebuild_total_secs, "Rebuilding", "Other jobs wait"),
        };
        let packages = &plan.packages;
        let reason = if started.elapsed() >= Duration::from_secs(limit) {
            "The time is up"
        } else {
            let (number, all, derivation) = (index + 1, packages.len(), &packages[index]);
            let shown = ProgressRequest {
                log_reset: Some(format!(
                    "{log}{doing} derivation {number} of {all}: {derivation}\n"
                )),
                ..ProgressRequest::default()
            };
            let (id, token) = (&self.job.job_id, &self.job.lease_token);
            // Without an answer, the heartbeat decides whether the job goes on.
            let answer = self.client.progress(id, token, &shown).await;
            if index == 0 || !answer.is_ok_and(|answer| answer.urgent_waiting) {
                return false;
            }
            others
        };
        let left = packages.len() - index;
        let _ = writeln!(
            log,
            "{reason}; {left} derivation(s) are left for the next run."
        );
        true
    }

    /// Rebuilds the packages of the plan, one at a time.
    async fn reproducibility(&self) -> anyhow::Result<CompleteRequest> {
        let (plan, mut request) = match self.evaluate_and_plan().await? {
            Ok(planned) => planned,
            Err(failure) => return Ok(failure.into()),
        };
        let log = &mut request.log_tail;
        log.push_str(&plan.note);
        let started = Instant::now();
        let mut nar_bytes = self.job.limits.rebuild_nar_bytes;
        for (index, derivation) in plan.packages.iter().enumerate() {
            if self.ends_before(&plan, index, started, log).await {
                break;
            }
            let outcome = self.rebuild(derivation, &mut nar_bytes).await?;
            request.repro.push(outcome);
        }
        Ok(request)
    }

    /// Adds the packages of the plan to the project's binary cache, one at a time.
    async fn fill_cache(&self) -> anyhow::Result<CompleteRequest> {
        let (plan, mut request) = match self.evaluate_and_plan().await? {
            Ok(planned) => planned,
            Err(failure) => return Ok(failure.into()),
        };
        let log = &mut request.log_tail;
        log.push_str(&plan.note);
        let started = Instant::now();
        for (index, derivation) in plan.packages.iter().enumerate() {
            if self.ends_before(&plan, index, started, log).await {
                break;
            }
            let error = self.add_to_cache(derivation, log).await.err();
            let error = error.map(|error| format!("{error:#}"));
            if let Some(error) = &error {
                let _ = writeln!(log, "{derivation}: {error}");
                if index > 0 {
                    // Perhaps the VM is at fault.
                    log.push_str("The next run tries it in a new VM.\n");
                    break;
                }
            }
            request.attempted.push(CacheAttempt {
                derivation: derivation.clone(),
                error,
            });
        }
        Ok(request)
    }

    async fn add_to_cache(&self, derivation: &str, log: &mut String) -> anyhow::Result<()> {
        let limit = Duration::from_secs(self.job.limits.optional_build_secs);
        let built = self.session.build(derivation, limit).await;
        built.context("It does not build")?;
        self.publish(&[derivation], log).await
    }

    /// Rebuilds `derivation` and uploads the NARs of outputs that differ, as far as `nar_bytes` are left.
    async fn rebuild(&self, derivation: &str, nar_bytes: &mut u64) -> anyhow::Result<ReproOutcome> {
        let nars = tempfile::Builder::new()
            .prefix("rebuild-")
            .tempdir_in(self.files)?;
        let kind = RunnerFileKind::ReproNar;
        let max = kind.max_bytes().min(*nar_bytes);
        let limit = Duration::from_secs(self.job.limits.rebuild_secs);
        let mut outcome = self
            .session
            .rebuild(derivation, limit, max, nars.path())
            .await?;
        for (index, output) in outcome.outputs.iter_mut().enumerate() {
            if !output.has_nars {
                continue;
            }
            for rebuilt in [false, true] {
                let name = ReproOutput::nar_name(derivation, index, rebuilt)
                    .context("a rebuilt derivation has a bad name")?;
                let file = nars.path().join(&name);
                let size = file.metadata()?.len();
                // The hashes say that it differs, also without the files.
                if size > *nar_bytes {
                    output.has_nars = false;
                    break;
                }
                self.client
                    .upload_file(self.job, kind, &name, &file)
                    .await?;
                *nar_bytes -= size;
            }
        }
        keep_end(&mut outcome.log, MAX_REBUILD_LOG_BYTES);
        Ok(outcome)
    }
}
