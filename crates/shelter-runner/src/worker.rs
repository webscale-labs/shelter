//! Concurrent long-poll worker pool driving any [`SandboxBackend`].

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::Deserialize;
use shelter_proto::runner::{
    ClaimedJob, CompleteRequest, HeartbeatRequest, PollRequest, ProgressRequest, RunnerJobKind,
    RunnerJobStatus, SshCertRequest,
};
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use tokio::sync::{Semaphore, mpsc, watch};

use crate::archive::{extract_source_tar_gz, has_nix_entrypoint};
use crate::backend::{
    BackendSessionSpec, CacheMode, EffectRunSpec, PinnedTreeInput, SandboxBackend,
};
use crate::client::RunnerClient;
use crate::pins::extract_pins_with_options;
use crate::ssh_agent::{EphemeralKeypair, RunnerSshAgent};
use shelter_proto::pins::ExtraFetchHost;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const PROGRESS_THROTTLE: Duration = Duration::from_millis(400);
const NO_FLAKE_LOG: &str = "No flake.nix or Tack entrypoint (.tack/pins.toml with ci.nix or default.nix) at this revision; no packages or checks to run.";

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
        }
    }

    /// Runs the long-poll loop until `shutdown` fires, then waits for in-flight jobs to drain.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff = Duration::from_secs(1);
        let mut handles = Vec::new();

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

            let req = PollRequest {
                systems: vec![self.backend.system().to_owned()],
                labels: self.config.labels.clone(),
                image_id: Some(self.backend.image_id().to_owned()),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                active_jobs: self.active_jobs.load(Ordering::Relaxed),
                max_jobs: self.config.concurrency,
                wait_secs: Some(self.config.poll_wait_secs),
            };

            let poll_res = tokio::select! {
                _ = shutdown.changed() => {
                    drop(permit);
                    break;
                }
                res = self.client.poll(&req) => res,
            };

            match poll_res {
                Ok(Some(job)) => {
                    backoff = Duration::from_secs(1);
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
                    active.fetch_add(1, Ordering::Relaxed);
                    handles.push(tokio::spawn(async move {
                        let _permit = permit;
                        execute_job(&client, &backend, &active, job).await;
                        active.fetch_sub(1, Ordering::Relaxed);
                    }));
                    handles.retain(|h: &tokio::task::JoinHandle<()>| !h.is_finished());
                }
                Ok(None) => {
                    backoff = Duration::from_secs(1);
                    drop(permit);
                }
                Err(err) => {
                    drop(permit);
                    tracing::warn!(%err, retry_secs = backoff.as_secs(), "poll failed; backing off");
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

/// Runs one claimed job end-to-end and submits `/complete`.
pub async fn execute_job<B: SandboxBackend + 'static>(
    client: &RunnerClient,
    backend: &Arc<B>,
    active_jobs: &Arc<AtomicU32>,
    job: ClaimedJob,
) {
    let started = Instant::now();
    let cancelled = Arc::new(AtomicBool::new(false));
    let (hb_stop_tx, mut hb_stop_rx) = watch::channel(false);

    // Spawn periodic lease heartbeat task.
    let hb_task = {
        let client = client.clone();
        let job_id = job.job_id.clone();
        let lease_token = job.lease_token.clone();
        let image_id = backend.image_id().to_owned();
        let active_jobs = active_jobs.clone();
        let cancelled = cancelled.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(HEARTBEAT_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = hb_stop_rx.changed() => break,
                    _ = ticker.tick() => {
                        let req = HeartbeatRequest {
                            active_jobs: active_jobs.load(Ordering::Relaxed),
                            image_id: Some(image_id.clone()),
                        };
                        match client.heartbeat(&job_id, &lease_token, &req).await {
                            Ok(resp) if resp.cancelled => {
                                tracing::info!(job_id = %job_id, "server signalled job cancellation");
                                cancelled.store(true, Ordering::Relaxed);
                                break;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(job_id = %job_id, %err, "heartbeat failed");
                            }
                        }
                    }
                }
            }
        })
    };

    let complete_req = match run_job_inner(client, backend, &job, &cancelled).await {
        Ok(mut req) => {
            req.elapsed_ms = Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX));
            req.image_id = Some(backend.image_id().to_owned());
            req
        }
        Err(err) => {
            tracing::warn!(job_id = %job.job_id, error = format_args!("{err:#}"), "job execution error");
            CompleteRequest {
                status: RunnerJobStatus::Error,
                manifest_json: None,
                report_json: None,
                graph_json: None,
                result_json: None,
                log_tail: format!("{err:#}"),
                elapsed_ms: Some(i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX)),
                image_id: Some(backend.image_id().to_owned()),
            }
        }
    };

    let _ = hb_stop_tx.send(true);
    let _ = hb_task.await;

    // Submit completion (with short retries on transient network failure; endpoint is idempotent).
    for attempt in 1..=3 {
        match client
            .complete(&job.job_id, &job.lease_token, &complete_req)
            .await
        {
            Ok(_) => {
                tracing::info!(
                    job_id = %job.job_id,
                    status = ?complete_req.status,
                    elapsed_ms = ?complete_req.elapsed_ms,
                    "job completed"
                );
                return;
            }
            Err(err) => {
                tracing::warn!(
                    job_id = %job.job_id,
                    attempt,
                    %err,
                    "failed to submit job completion"
                );
                tokio::time::sleep(Duration::from_secs(attempt * 2)).await;
            }
        }
    }
}

async fn run_job_inner<B: SandboxBackend>(
    client: &RunnerClient,
    backend: &Arc<B>,
    job: &ClaimedJob,
    cancelled: &Arc<AtomicBool>,
) -> anyhow::Result<CompleteRequest> {
    // 1. Download and safely extract commit source checkout.
    let tar_gz = client.download_source(job).await?;
    let temp = tempfile::Builder::new()
        .prefix("shelter-runner-src-")
        .tempdir()
        .context("create source tempdir")?;
    let source_dir = temp.path().join("source");
    let source_dir_clone = source_dir.clone();
    tokio::task::spawn_blocking(move || extract_source_tar_gz(&tar_gz, &source_dir_clone))
        .await??;

    if job.kind == RunnerJobKind::Effect {
        return run_effect_job(client, backend.as_ref(), job, &source_dir, cancelled).await;
    }

    if !has_nix_entrypoint(&source_dir)? {
        let empty_manifest = serde_json::json!({
            "description": null,
            "eval_status": "complete",
            "outputs": []
        })
        .to_string();
        return Ok(CompleteRequest {
            status: RunnerJobStatus::Passed,
            manifest_json: (job.kind != RunnerJobKind::ProposalCheck).then_some(empty_manifest),
            report_json: None,
            graph_json: None,
            result_json: None,
            log_tail: NO_FLAKE_LOG.to_owned(),
            elapsed_ms: None,
            image_id: None,
        });
    }

    if cancelled.load(Ordering::Relaxed) {
        return Ok(cancelled_complete());
    }

    // 2. Extract locked GitHub, tarball, Git, GitLab, and SourceHut pins.
    let extra_fetch_hosts: Vec<ExtraFetchHost> = job
        .extra_fetch_hosts
        .iter()
        .map(|h| ExtraFetchHost {
            host: h.host.clone(),
            allow_private: h.allow_private,
        })
        .collect();
    let source_for_pins = source_dir.clone();
    let hosts_for_pins = extra_fetch_hosts.clone();
    let pins = tokio::task::spawn_blocking(move || {
        extract_pins_with_options(&source_for_pins, None, &hosts_for_pins)
    })
    .await??;

    let cache = if job.read_write_build_cache {
        CacheMode::ReadWrite {
            project: job.project_cache_key.clone(),
        }
    } else {
        CacheMode::Read {
            project: job.project_cache_key.clone(),
        }
    };

    if job.kind == RunnerJobKind::ProposalCheck {
        let _ = client
            .progress(
                &job.job_id,
                &job.lease_token,
                &ProgressRequest {
                    log_reset: Some("Preparing locked dependencies…".into()),
                    ..Default::default()
                },
            )
            .await;
    }

    // 2b. Download and safely extract Shelter-hosted pinned trees (C2).
    let mut pinned_trees = Vec::with_capacity(job.pinned_trees.len());
    for (idx, tree_ref) in job.pinned_trees.iter().enumerate() {
        let tree_tar_gz = client.download_pinned_tree(job, tree_ref).await?;
        let tree_dir = temp.path().join(format!("pinned-tree-{idx}"));
        let tree_dir_clone = tree_dir.clone();
        tokio::task::spawn_blocking(move || extract_source_tar_gz(&tree_tar_gz, &tree_dir_clone))
            .await??;
        pinned_trees.push(PinnedTreeInput {
            path: tree_dir,
            nar_hash: tree_ref.nar_hash.clone(),
        });
    }

    // 3. Boot sandbox session.
    let session = backend
        .start(BackendSessionSpec {
            source: &source_dir,
            github_pins: &pins.github,
            tarball_pins: &pins.tarballs,
            git_pins: &pins.git,
            gitlab_pins: &pins.gitlab,
            sourcehut_pins: &pins.sourcehut,
            pinned_trees: &pinned_trees,
            extra_fetch_hosts: &extra_fetch_hosts,
            fetch_credentials: job.fetch_credentials.as_ref(),
            cache: &cache,
        })
        .await?;

    let outcome = match job.kind {
        RunnerJobKind::Eval => run_eval(session.as_ref()).await,
        RunnerJobKind::ProposalCheck => {
            run_proposal_check(client, session.as_ref(), job, cancelled).await
        }
        RunnerJobKind::Trunk => run_trunk(client, backend.as_ref(), session.as_ref(), job).await,
        RunnerJobKind::Effect => unreachable!("effect jobs return before NixSession boot"),
    };

    session.close().await;
    outcome
}

async fn run_effect_job(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    job: &ClaimedJob,
    source_dir: &std::path::Path,
    cancelled: &Arc<AtomicBool>,
) -> anyhow::Result<CompleteRequest> {
    let Some(effect) = job.effect.as_ref() else {
        return Ok(CompleteRequest {
            status: RunnerJobStatus::Error,
            manifest_json: None,
            report_json: None,
            graph_json: None,
            result_json: None,
            log_tail: "Server did not deliver effect configuration for this job.".to_owned(),
            elapsed_ms: None,
            image_id: None,
        });
    };
    if cancelled.load(Ordering::Relaxed) {
        return Ok(cancelled_complete());
    }

    let started = Instant::now();
    let (agent, ca_key_id) = if effect.ssh_enabled {
        let keypair = EphemeralKeypair::generate()?;
        let cert_resp = client
            .request_ssh_cert(
                &job.job_id,
                &job.lease_token,
                &SshCertRequest {
                    public_key: keypair.public_key_openssh().to_owned(),
                    remaining_timeout_secs: Some(effect.timeout_secs),
                },
            )
            .await
            .context("request ephemeral SSH CA certificate")?;
        let agent = RunnerSshAgent::start(keypair, &cert_resp.certificate, &cert_resp.key_id)?;
        (agent, Some(cert_resp.key_id))
    } else {
        (RunnerSshAgent::start_empty()?, None)
    };

    let outcome = backend
        .run_effect(EffectRunSpec {
            source: source_dir,
            project_path: &job.project_path,
            commit_id: &job.commit_id,
            config: effect,
            ssh_agent_socket: agent.socket_path(),
        })
        .await?;

    let mut secrets_used = BTreeSet::new();
    let mut hosts_used = BTreeSet::new();
    for (rule_id, count) in &outcome.credential_hits {
        if *count == 0 {
            continue;
        }
        if let Some(rule) = effect.http_rules.iter().find(|r| &r.rule_id == rule_id) {
            secrets_used.insert(rule.secret_name.clone());
            hosts_used.insert(rule.host.clone());
        }
    }
    for host in &effect.allowed_deploy_hosts {
        hosts_used.insert(host.host.clone());
    }
    let summary = serde_json::json!({
        "exit_code": outcome.exit_code,
        "duration_ms": i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX),
        "secrets_used": secrets_used.into_iter().collect::<Vec<_>>(),
        "hosts_used": hosts_used.into_iter().collect::<Vec<_>>(),
        "enters_vm_secrets": effect.enters_vm_secrets,
        "ssh_sign_count": agent.sign_count() as i64,
        "ca_key_id": ca_key_id,
    });

    Ok(CompleteRequest {
        status: outcome.status,
        manifest_json: None,
        report_json: None,
        graph_json: None,
        result_json: Some(summary.to_string()),
        log_tail: outcome.log,
        elapsed_ms: None,
        image_id: None,
    })
}

fn cancelled_complete() -> CompleteRequest {
    CompleteRequest {
        status: RunnerJobStatus::Error,
        manifest_json: None,
        report_json: None,
        graph_json: None,
        result_json: None,
        log_tail: "Job cancelled by server.".to_owned(),
        elapsed_ms: None,
        image_id: None,
    }
}

async fn run_eval(session: &dyn crate::backend::SandboxSession) -> anyhow::Result<CompleteRequest> {
    match session.evaluate().await {
        Ok(eval) => {
            let manifest_json =
                String::from_utf8(eval.manifest).context("manifest is not valid UTF-8")?;
            let has_error = manifest_has_system_error(&manifest_json, None);
            Ok(CompleteRequest {
                status: if has_error {
                    RunnerJobStatus::Failed
                } else {
                    RunnerJobStatus::Passed
                },
                manifest_json: Some(manifest_json),
                report_json: None,
                graph_json: None,
                result_json: None,
                log_tail: eval.diagnostics,
                elapsed_ms: None,
                image_id: None,
            })
        }
        Err(fail) => Ok(CompleteRequest {
            status: fail.status,
            manifest_json: None,
            report_json: None,
            graph_json: None,
            result_json: None,
            log_tail: fail.message,
            elapsed_ms: None,
            image_id: None,
        }),
    }
}

async fn run_proposal_check(
    client: &RunnerClient,
    session: &dyn crate::backend::SandboxSession,
    job: &ClaimedJob,
    cancelled: &Arc<AtomicBool>,
) -> anyhow::Result<CompleteRequest> {
    // Channel bridges synchronous `check_streaming` callback to throttled async `/progress` POSTs.
    let (tx, mut rx) = mpsc::channel::<(String, Option<String>)>(16);
    let pusher = {
        let client = client.clone();
        let job_id = job.job_id.clone();
        let lease_token = job.lease_token.clone();
        let cancelled = cancelled.clone();
        tokio::spawn(async move {
            let mut last_sent = Instant::now() - PROGRESS_THROTTLE;
            let mut pending: Option<(String, Option<String>)> = None;
            loop {
                tokio::select! {
                    msg = rx.recv() => {
                        match msg {
                            Some(item) => {
                                pending = Some(item);
                                if last_sent.elapsed() >= PROGRESS_THROTTLE
                                    && let Some((log, graph)) = pending.take()
                                {
                                    last_sent = Instant::now();
                                    if let Ok(resp) = client
                                        .progress(
                                            &job_id,
                                            &lease_token,
                                            &ProgressRequest {
                                                log_reset: Some(log),
                                                graph_json: graph,
                                                ..Default::default()
                                            },
                                        )
                                        .await
                                        && resp.cancelled
                                    {
                                        cancelled.store(true, Ordering::Relaxed);
                                    }
                                }
                            }
                            None => {
                                if let Some((log, graph)) = pending.take() {
                                    let _ = client
                                        .progress(
                                            &job_id,
                                            &job_token_ref(&lease_token),
                                            &ProgressRequest {
                                                log_reset: Some(log),
                                                graph_json: graph,
                                                ..Default::default()
                                            },
                                        )
                                        .await;
                                }
                                break;
                            }
                        }
                    }
                    _ = tokio::time::sleep(PROGRESS_THROTTLE), if pending.is_some() => {
                        if let Some((log, graph)) = pending.take() {
                            last_sent = Instant::now();
                            if let Ok(resp) = client
                                .progress(
                                    &job_id,
                                    &lease_token,
                                    &ProgressRequest {
                                        log_reset: Some(log),
                                        graph_json: graph,
                                        ..Default::default()
                                    },
                                )
                                .await
                                && resp.cancelled
                            {
                                cancelled.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        })
    };

    let mut on_update = |log: &str, graph: Option<&str>| {
        let _ = tx.try_send((log.to_owned(), graph.map(str::to_owned)));
    };
    let outcome = session.check_streaming(&[], &mut on_update).await;
    drop(tx);
    let _ = pusher.await;

    Ok(CompleteRequest {
        status: outcome.status,
        manifest_json: None,
        report_json: outcome.report_json,
        graph_json: outcome.graph_json,
        result_json: None,
        log_tail: outcome.log,
        elapsed_ms: None,
        image_id: None,
    })
}

fn job_token_ref(token: &str) -> &str {
    token
}

async fn run_trunk(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    session: &dyn crate::backend::SandboxSession,
    job: &ClaimedJob,
) -> anyhow::Result<CompleteRequest> {
    let mut log = String::new();
    let manifest_json = match session.evaluate().await {
        Ok(eval) => {
            log.push_str(&eval.diagnostics);
            String::from_utf8(eval.manifest).context("manifest is not valid UTF-8")?
        }
        Err(fail) => {
            log.push_str(&fail.message);
            let mut graph_json = None;
            if fail.status != RunnerJobStatus::TimedOut {
                let mut noop = |_: &str, _: Option<&str>| {};
                let check = session.check_streaming(&[], &mut noop).await;
                log.push_str("\n\nChecks:\n");
                log.push_str(&check.log);
                graph_json = check.graph_json;
            }
            return Ok(CompleteRequest {
                status: fail.status,
                manifest_json: None,
                report_json: None,
                graph_json,
                result_json: None,
                log_tail: log,
                elapsed_ms: None,
                image_id: None,
            });
        }
    };

    let package_drvs: Vec<String> = if !job.packages_to_build.is_empty() {
        job.packages_to_build.clone()
    } else {
        packages_for_system(&manifest_json, &job.target_system)
    };
    let pkg_refs: Vec<&str> = package_drvs.iter().map(String::as_str).collect();
    let _ = writeln!(
        log,
        "Building {} {} package derivation(s) and running checks.",
        pkg_refs.len(),
        job.target_system
    );

    let mut noop = |_: &str, _: Option<&str>| {};
    let check = session.check_streaming(&pkg_refs, &mut noop).await;
    log.push_str(&check.log);

    let mut status = check.status;
    if status == RunnerJobStatus::Passed && job.allow_cache_publish && !pkg_refs.is_empty() {
        match upload_trunk_nars(client, backend, session, job, &pkg_refs).await {
            Ok(upload_log) => log.push_str(&upload_log),
            Err(err) => {
                let _ = writeln!(log, "\nNix binary cache: artifact upload failed: {err:#}");
            }
        }
    }

    if status == RunnerJobStatus::Passed
        && manifest_has_system_error(&manifest_json, Some(&job.target_system))
    {
        status = RunnerJobStatus::Failed;
    }

    Ok(CompleteRequest {
        status,
        manifest_json: Some(manifest_json),
        report_json: check.report_json,
        graph_json: check.graph_json,
        result_json: None,
        log_tail: log,
        elapsed_ms: None,
        image_id: None,
    })
}

async fn upload_trunk_nars(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    session: &dyn crate::backend::SandboxSession,
    job: &ClaimedJob,
    packages: &[&str],
) -> anyhow::Result<String> {
    std::fs::create_dir_all(backend.scratch_dir())?;
    let std_file = tempfile::tempfile_in(backend.scratch_dir())?;
    let mut file = tokio::fs::File::from_std(std_file);
    session.export_nars(packages, &mut file).await?;
    file.flush().await?;
    file.seek(std::io::SeekFrom::Start(0)).await?;
    let resp = client
        .upload_artifacts(&job.job_id, &job.lease_token, file)
        .await?;
    Ok(resp.log)
}

#[derive(Deserialize)]
struct ManifestPeek {
    #[serde(default)]
    outputs: Vec<ManifestOutputPeek>,
}

#[derive(Deserialize)]
struct ManifestOutputPeek {
    kind: String,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    derivation: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn packages_for_system(manifest_json: &str, system: &str) -> Vec<String> {
    let Ok(parsed) = serde_json::from_str::<ManifestPeek>(manifest_json) else {
        return Vec::new();
    };
    let mut drvs = Vec::new();
    for out in parsed.outputs {
        if out.kind == "packages"
            && out.system.as_deref() == Some(system)
            && out.error.is_none()
            && let Some(drv) = out.derivation
            && !drvs.contains(&drv)
        {
            drvs.push(drv);
        }
    }
    drvs
}

fn manifest_has_system_error(manifest_json: &str, system: Option<&str>) -> bool {
    let Ok(parsed) = serde_json::from_str::<ManifestPeek>(manifest_json) else {
        return false;
    };
    parsed.outputs.iter().any(|out| {
        out.error.is_some()
            && match system {
                Some(sys) => out.system.as_deref().is_none_or(|s| s == sys),
                None => true,
            }
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use tokio::io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::backend::{
        CheckOutcome, EffectRunOutcome, EvalFailure, EvalOutput, ProgressCallback, SandboxSession,
    };

    struct MockBackend {
        scratch: tempfile::TempDir,
        manifest: String,
    }

    #[async_trait]
    impl SandboxBackend for MockBackend {
        fn system(&self) -> &str {
            "aarch64-linux"
        }
        fn image_id(&self) -> &str {
            "mock-img-1"
        }
        fn scratch_dir(&self) -> &Path {
            self.scratch.path()
        }
        async fn start(
            &self,
            _spec: BackendSessionSpec<'_>,
        ) -> anyhow::Result<Box<dyn SandboxSession>> {
            Ok(Box::new(MockSession {
                manifest: self.manifest.clone(),
            }))
        }
        async fn run_effect(&self, spec: EffectRunSpec<'_>) -> anyhow::Result<EffectRunOutcome> {
            assert!(
                spec.ssh_agent_socket.exists(),
                "runner SSH agent socket should exist while effect runs"
            );
            Ok(EffectRunOutcome {
                status: RunnerJobStatus::Passed,
                exit_code: Some(0),
                log: format!("deployed {}\n", spec.config.effect_name),
                credential_hits: vec![("rule:api".into(), 2)],
            })
        }
    }

    struct MockSession {
        manifest: String,
    }

    #[async_trait]
    impl SandboxSession for MockSession {
        async fn evaluate(&self) -> Result<EvalOutput, EvalFailure> {
            Ok(EvalOutput {
                manifest: self.manifest.as_bytes().to_vec(),
                diagnostics: "eval ok\n".into(),
            })
        }
        async fn check_streaming(
            &self,
            _packages: &[&str],
            on_update: ProgressCallback<'_>,
        ) -> CheckOutcome {
            on_update("building demo...\n", None);
            CheckOutcome {
                status: RunnerJobStatus::Passed,
                log: "building demo...\nall checks passed\n".into(),
                report_json: None,
                graph_json: None,
            }
        }
        async fn export_nars(
            &self,
            _packages: &[&str],
            out: &mut (dyn AsyncWrite + Unpin + Send),
        ) -> anyhow::Result<u64> {
            let payload = b"mock-nar-tar-stream";
            out.write_all(payload).await?;
            Ok(payload.len() as u64)
        }
        async fn close(self: Box<Self>) {}
    }

    fn make_source_tar_gz() -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let data = b"{ outputs = _: {}; }";
        let mut hdr = tar::Header::new_gnu();
        hdr.set_size(data.len() as u64);
        hdr.set_mode(0o644);
        hdr.set_mtime(1_700_000_000);
        hdr.set_cksum();
        tar.append_data(&mut hdr, "source/flake.nix", &data[..])
            .unwrap();
        let raw = tar.into_inner().unwrap();

        let mut def = zlib_rs::Deflate::new(6, true, 16 + 15);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 4096];
        let mut pos = 0;
        loop {
            let bi = def.total_in();
            let bo = def.total_out();
            let flush = if pos >= raw.len() {
                zlib_rs::DeflateFlush::Finish
            } else {
                zlib_rs::DeflateFlush::NoFlush
            };
            let st = def.compress(&raw[pos..], &mut buf, flush).unwrap();
            pos += (def.total_in() - bi) as usize;
            out.extend_from_slice(&buf[..(def.total_out() - bo) as usize]);
            if st == zlib_rs::Status::StreamEnd {
                break;
            }
        }
        out
    }

    #[tokio::test]
    async fn executes_trunk_job_end_to_end_against_http_server() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tar_gz = make_source_tar_gz();
        let seen_artifacts = Arc::new(Mutex::new(Vec::<u8>::new()));
        let seen_complete = Arc::new(Mutex::new(None::<CompleteRequest>));
        let sa = seen_artifacts.clone();
        let sc = seen_complete.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let tar_gz = tar_gz.clone();
                let sa = sa.clone();
                let sc = sc.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len: usize = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = sock.read(&mut tmp).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = &buf[header_end..header_end + content_len];
                    let first_line = headers.lines().next().unwrap_or("");
                    let (status, ctype, resp_body): (&str, &str, Vec<u8>) =
                        if first_line.starts_with("GET /api/v1/runner/jobs/7/source") {
                            ("200 OK", "application/gzip", tar_gz)
                        } else if first_line.starts_with("POST /api/v1/runner/jobs/7/artifacts") {
                            *sa.lock().unwrap() = body.to_vec();
                            (
                                "200 OK",
                                "application/json",
                                serde_json::to_vec(&shelter_proto::runner::ArtifactUploadResponse {
                                    published: 1,
                                    total: 1,
                                    log: "\nNix binary cache: published 1 of 1 store path(s).\n"
                                        .into(),
                                })
                                .unwrap(),
                            )
                        } else if first_line.starts_with("POST /api/v1/runner/jobs/7/complete") {
                            let req: CompleteRequest = serde_json::from_slice(body).unwrap();
                            *sc.lock().unwrap() = Some(req);
                            (
                                "200 OK",
                                "application/json",
                                br#"{"accepted":true}"#.to_vec(),
                            )
                        } else {
                            ("404 Not Found", "text/plain", b"not found".to_vec())
                        };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let drv = "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo.drv";
        let manifest = serde_json::json!({
            "description": "demo",
            "outputs": [{
                "kind": "packages",
                "system": "aarch64-linux",
                "name": "default",
                "derivation": drv,
                "fingerprint": null
            }]
        })
        .to_string();
        let backend = Arc::new(MockBackend {
            scratch: tempfile::tempdir().unwrap(),
            manifest,
        });
        let client = RunnerClient::new(&format!("http://{addr}"), "shlr_test".into()).unwrap();
        let active = Arc::new(AtomicU32::new(1));
        let job = ClaimedJob {
            job_id: "7".into(),
            kind: RunnerJobKind::Trunk,
            project_path: "alice/demo".into(),
            project_cache_key: "project_01".into(),
            commit_id: "deadbeef".into(),
            before_commit: None,
            proposal_number: None,
            target_system: "aarch64-linux".into(),
            lease_token: "shlj_test".into(),
            lease_ttl_secs: 60,
            source_url: "/api/v1/runner/jobs/7/source".into(),
            pinned_trees: vec![],
            extra_fetch_hosts: vec![],
            fetch_credentials: None,
            effect: None,
            packages_to_build: vec![],
            allow_cache_publish: true,
            read_write_build_cache: true,
            limits: Default::default(),
        };

        execute_job(&client, &backend, &active, job).await;

        assert_eq!(*seen_artifacts.lock().unwrap(), b"mock-nar-tar-stream");
        let completed = seen_complete.lock().unwrap().clone().unwrap();
        assert_eq!(completed.status, RunnerJobStatus::Passed);
        assert!(completed.manifest_json.is_some());
        assert!(completed.log_tail.contains("published 1 of 1"));
    }

    #[tokio::test]
    async fn executes_effect_job_with_ssh_cert_and_reports_result_json() {
        use shelter_proto::runner::{
            EffectCredentialRuleRef, EffectHostEntryRef, EffectJobConfig, SshCertResponse,
        };
        use ssh_key::certificate::{Builder as CertBuilder, CertType};
        use ssh_key::{HashAlg, PrivateKey, PublicKey};

        let mut ca_seed = [0u8; 32];
        getrandom::fill(&mut ca_seed).unwrap();
        let ca_priv = PrivateKey::from(ssh_key::private::Ed25519Keypair::from_seed(&ca_seed));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let tar_gz = make_source_tar_gz();
        let seen_complete = Arc::new(Mutex::new(None::<CompleteRequest>));
        let seen_cert_req = Arc::new(Mutex::new(false));
        let sc = seen_complete.clone();
        let scr = seen_cert_req.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let tar_gz = tar_gz.clone();
                let sc = sc.clone();
                let scr = scr.clone();
                let ca_priv = ca_priv.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let header_end;
                    loop {
                        let n = sock.read(&mut tmp).await.unwrap();
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = pos + 4;
                            break;
                        }
                    }
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_len: usize = headers
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_len {
                        let n = sock.read(&mut tmp).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                    }
                    let body = &buf[header_end..header_end + content_len];
                    let first_line = headers.lines().next().unwrap_or("");
                    let (status, ctype, resp_body): (&str, &str, Vec<u8>) =
                        if first_line.starts_with("GET /api/v1/runner/jobs/9/source") {
                            ("200 OK", "application/gzip", tar_gz)
                        } else if first_line.starts_with("POST /api/v1/runner/jobs/9/ssh-cert") {
                            *scr.lock().unwrap() = true;
                            let req: SshCertRequest = serde_json::from_slice(body).unwrap();
                            let pubkey = PublicKey::from_openssh(&req.public_key).unwrap();
                            let mut builder = CertBuilder::new_with_random_nonce(
                                &mut ssh_key::rand_core::OsRng,
                                pubkey.key_data().clone(),
                                1_700_000_000,
                                1_800_000_000,
                            )
                            .unwrap();
                            builder.cert_type(CertType::User).unwrap();
                            builder.key_id("alice/demo:job-9").unwrap();
                            builder.valid_principal("deploy").unwrap();
                            let cert = builder.sign(&ca_priv).unwrap();
                            let resp = SshCertResponse {
                                certificate: cert.to_openssh().unwrap(),
                                key_id: "alice/demo:job-9".into(),
                                ca_fingerprint: ca_priv.public_key().fingerprint(HashAlg::Sha256).to_string(),
                                valid_after: 1_700_000_000,
                                valid_before: 1_800_000_000,
                            };
                            ("200 OK", "application/json", serde_json::to_vec(&resp).unwrap())
                        } else if first_line.starts_with("POST /api/v1/runner/jobs/9/complete") {
                            let req: CompleteRequest = serde_json::from_slice(body).unwrap();
                            *sc.lock().unwrap() = Some(req);
                            ("200 OK", "application/json", br#"{"accepted":true}"#.to_vec())
                        } else {
                            ("404 Not Found", "text/plain", b"not found".to_vec())
                        };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp_body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&resp_body).await;
                });
            }
        });

        let backend = Arc::new(MockBackend {
            scratch: tempfile::tempdir().unwrap(),
            manifest: "{}".into(),
        });
        let client = RunnerClient::new(&format!("http://{addr}"), "shlr_test".into()).unwrap();
        let active = Arc::new(AtomicU32::new(1));
        let job = ClaimedJob {
            job_id: "9".into(),
            kind: RunnerJobKind::Effect,
            project_path: "alice/demo".into(),
            project_cache_key: "project_01".into(),
            commit_id: "deadbeef".into(),
            before_commit: None,
            proposal_number: None,
            target_system: "aarch64-linux".into(),
            lease_token: "shlj_effect".into(),
            lease_ttl_secs: 60,
            source_url: "/api/v1/runner/jobs/9/source".into(),
            pinned_trees: vec![],
            extra_fetch_hosts: vec![],
            fetch_credentials: None,
            effect: Some(EffectJobConfig {
                effect_name: "deploy-prod".into(),
                bookmark: Some("main".into()),
                timeout_secs: 300,
                allowed_deploy_hosts: vec![EffectHostEntryRef {
                    host: "prod.example.com:22".into(),
                    allow_private: false,
                }],
                known_hosts: String::new(),
                secrets_json: "{}".into(),
                enters_vm_secrets: vec!["aws-creds".into()],
                http_rules: vec![EffectCredentialRuleRef {
                    rule_id: "rule:api".into(),
                    secret_name: "api-token".into(),
                    host: "api.example.com:443".into(),
                    header: Some("authorization".into()),
                    placeholder: "shlsec_test".into(),
                    real_value: "secret-val".into(),
                    allow_plain_http: false,
                }],
                ssh_enabled: true,
            }),
            packages_to_build: vec![],
            allow_cache_publish: false,
            read_write_build_cache: false,
            limits: Default::default(),
        };

        execute_job(&client, &backend, &active, job).await;

        assert!(*seen_cert_req.lock().unwrap(), "runner should request /ssh-cert");
        let completed = seen_complete.lock().unwrap().clone().unwrap();
        assert_eq!(completed.status, RunnerJobStatus::Passed);
        assert!(completed.log_tail.contains("deployed deploy-prod"));
        let res: serde_json::Value =
            serde_json::from_str(completed.result_json.as_deref().unwrap()).unwrap();
        assert_eq!(res["exit_code"], 0);
        assert_eq!(res["ca_key_id"], "alice/demo:job-9");
        assert_eq!(res["secrets_used"], serde_json::json!(["api-token"]));
        assert_eq!(res["enters_vm_secrets"], serde_json::json!(["aws-creds"]));
    }
}
