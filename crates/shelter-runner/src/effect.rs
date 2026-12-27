//! Running a leased Hercules CI effect, and the dry runs of a scratch run, with the same executor as
//! the server.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, anyhow};
use async_trait::async_trait;
use bytes::Bytes;
use shelter_effects::{
    Certificate, DRY_RUN_LIMIT, DryRunReport, EffectHost, EffectSource, Executor,
};
use shelter_proto::runner::{
    ClaimedJob, CompleteRequest, EffectJobConfig, ProgressRequest, RunnerFileKind, SshCertRequest,
    derivation_file_name,
};
use tokio::sync::watch;

use crate::backend::{SandboxBackend, SandboxSession};
use crate::client::RunnerClient;

/// Runs the effect of `job` from its staged closure, or without one from the `session` that has its
/// commit. Dropping the future stops the VM. So does `stop` once it holds `true`, and then the request
/// still says which secrets the effect used.
pub async fn run_effect_job(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    job: &ClaimedJob,
    session: Option<&dyn SandboxSession>,
    stop: &watch::Receiver<bool>,
) -> anyhow::Result<CompleteRequest> {
    let config = job
        .effect
        .as_ref()
        .context("The server sent no configuration for this effect")?;
    let dir = tempfile::Builder::new()
        .prefix("effect-")
        .tempdir_in(backend.scratch_dir())?;
    let closure = dir.path().join("closure.tar");
    match session {
        Some(session) => {
            shelter_effects::export(
                &Source(session),
                backend.system(),
                &config.effect_name,
                &closure,
            )
            .await
            .context("The effect's inputs could not be built")?;
        }
        None => {
            let name =
                derivation_file_name(&config.derivation).context("The effect has no derivation")?;
            let found = client
                .download_file(job, RunnerFileKind::EffectClosure, name, &closure)
                .await?;
            anyhow::ensure!(found, "The server no longer has the effect's closure");
        }
    }
    let host = RemoteHost::new(client, job, backend.scratch_dir(), true);
    let mut stop = stop.clone();
    let stopped = async move {
        if stop.wait_for(|stop| *stop).await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    Ok(executor(backend)?
        .run_until(config, &closure, host, stopped)
        .await
        .into())
}

/// Runs the effects of the commit of `session` as `template` says: none of them sends anything. The
/// server gives a runner that may not run effects no template.
pub async fn run_dry_effects(
    client: &RunnerClient,
    backend: &dyn SandboxBackend,
    job: &ClaimedJob,
    session: &dyn SandboxSession,
    template: &EffectJobConfig,
) -> anyhow::Result<DryRunReport> {
    let dir = tempfile::Builder::new()
        .prefix("dry-run-")
        .tempdir_in(backend.scratch_dir())?;
    let host = RemoteHost::new(client, job, backend.scratch_dir(), false);
    let source = Source(session);
    let (executor, system) = (executor(backend)?, backend.system());
    shelter_effects::dry_run(
        executor,
        &source,
        template,
        system,
        host,
        dir.path(),
        DRY_RUN_LIMIT,
    )
    .await
}

fn executor(backend: &dyn SandboxBackend) -> anyhow::Result<&Executor> {
    backend
        .executor()
        .context("This runner's sandbox cannot run effects")
}

struct Source<'a>(&'a dyn SandboxSession);

#[async_trait]
impl EffectSource for Source<'_> {
    async fn manifest(&self) -> anyhow::Result<Vec<u8>> {
        match self.0.evaluate().await {
            Ok(evaluation) => Ok(evaluation.manifest),
            Err(failure) => Err(anyhow!(failure.message)),
        }
    }

    async fn export(&self, derivation: &str, target: &Path) -> anyhow::Result<()> {
        self.0.export_effect(derivation, target).await
    }
}

/// What an effect gets from the server, with the lease of its job.
struct RemoteHost {
    client: RunnerClient,
    job: ClaimedJob,
    scratch: std::path::PathBuf,
    /// Whether the job's log is that of the effect alone.
    streams: bool,
}

impl RemoteHost {
    fn new(client: &RunnerClient, job: &ClaimedJob, scratch: &Path, streams: bool) -> Arc<Self> {
        Arc::new(Self {
            client: client.clone(),
            job: job.clone(),
            scratch: scratch.to_owned(),
            streams,
        })
    }

    fn temporary(&self) -> anyhow::Result<tempfile::TempPath> {
        let file = tempfile::Builder::new()
            .prefix("effect-state-")
            .tempfile_in(&self.scratch)?;
        Ok(file.into_temp_path())
    }
}

#[async_trait]
impl EffectHost for RemoteHost {
    async fn certificate(&self, public_key: &str) -> anyhow::Result<Certificate> {
        let request = SshCertRequest {
            public_key: public_key.to_owned(),
            remaining_timeout_secs: None,
        };
        let signed = self
            .client
            .request_ssh_cert(&self.job.job_id, &self.job.lease_token, &request)
            .await?;
        Ok(Certificate {
            openssh: signed.certificate,
            key_id: signed.key_id,
        })
    }

    async fn read_state(&self, name: &str) -> anyhow::Result<Option<Bytes>> {
        let file = self.temporary()?;
        if !self
            .client
            .download_file(&self.job, RunnerFileKind::EffectState, name, &file)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(tokio::fs::read(&file).await?.into()))
    }

    async fn write_state(&self, name: &str, data: Bytes) -> anyhow::Result<()> {
        let file = self.temporary()?;
        tokio::fs::write(&file, &data).await?;
        self.client
            .upload_file(&self.job, RunnerFileKind::EffectState, name, &file)
            .await
    }

    async fn log(&self, log: String) {
        if !self.streams {
            return;
        }
        let request = ProgressRequest {
            log_reset: Some(log),
            ..ProgressRequest::default()
        };
        // The complete log follows with the result, and the heartbeat notices a lost lease.
        let _ = self
            .client
            .progress(&self.job.job_id, &self.job.lease_token, &request)
            .await;
    }
}
