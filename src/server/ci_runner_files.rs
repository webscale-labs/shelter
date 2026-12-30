//! The files that remote runners send and get with a lease: store paths for the binary cache (`/artifacts`), and
//! those of effects, indices, reports, rebuilds and sites (`/files`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use futures::StreamExt as _;
use shelter_proto::runner::{
    ArtifactUploadResponse, CompleteRequest, JobLimits, RunnerFileKind, SITE_FILE, SiteExport,
    derivation_file_name, is_file_name,
};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use treat::axum::body::Body;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::ci_automation::{Job, JobKind, TrunkArtifacts};
use crate::server::ci_cache;
use crate::server::ci_cache::Published;
use crate::server::ci_effects;
use crate::server::ci_manifest::Manifest;
use crate::server::ci_runner_api::{
    Answer, Lease, active_lease, bad_request, internal, json_error, json_ok, open_snapshot, plan,
};
use crate::server::ci_runners;
use crate::server::nix_cache::Bundle;
use crate::server::permits::Keyed;
use crate::server::project::Project;
use crate::server::project_data::ProjectFiles;
use crate::server::query::column;
use crate::server::scip_index::ScipResult;

/// Maximum raw NAR tar bundle size accepted by `/artifacts` (2 GiB, matching `playpen-nix`).
const MAX_ARTIFACT_BYTES: u64 = 2 << 30;

/// How many uploads all runners together may send at once, and those of one [`Lease::uploader`]. The
/// others wait.
const MAX_UPLOADS: usize = 16;
const MAX_OWN_UPLOADS: usize = 3;

/// The same for state files of effects. They are small, and an effect that waits for one may run out of
/// time after it has deployed.
const MAX_STATE_UPLOADS: usize = 32;
const MAX_OWN_STATE_UPLOADS: usize = 8;

/// How many bundles are checked and published at once, which takes memory for their files.
const MAX_BUNDLES: usize = 2;

/// How long an upload may send nothing, and how long it may take in all: as long as a runner waits.
const UPLOAD_IDLE: Duration = Duration::from_secs(60);
const UPLOAD_LIMIT: Duration = Duration::from_secs(1800);

/// The bytes per second that an upload has to keep up on average, after its first [`UPLOAD_IDLE`].
const UPLOAD_SPEED: u64 = 256 << 10;

/// The file with the [`Published`] store paths of a job, in its upload directory.
const PUBLISHED: &str = "published.json";

async fn acquire(slots: Arc<Semaphore>) -> OwnedSemaphorePermit {
    let permit = slots.acquire_owned().await;
    permit.expect("nothing closes these semaphores")
}

/// Places for uploads that receive their bodies.
struct Lane {
    /// By [`Lease::uploader`].
    own: Keyed<String>,
    all: Arc<Semaphore>,
}

/// Lets its upload receive its body.
struct UploadPermit {
    _own: OwnedSemaphorePermit,
    _all: OwnedSemaphorePermit,
}

impl Lane {
    fn new(max: usize, max_own: usize) -> Self {
        Self {
            own: Keyed::new(max_own),
            all: Arc::new(Semaphore::new(max)),
        }
    }

    /// Waits until the runner of `lease` may send a file.
    async fn receive(&self, lease: &Lease) -> UploadPermit {
        UploadPermit {
            _own: acquire(self.own.of(lease.uploader.clone())).await,
            _all: acquire(self.all.clone()).await,
        }
    }
}

/// Limits what uploads take of this server.
pub(crate) struct Uploads {
    /// One at a time for a job, since each counts what the job has sent before.
    jobs: Keyed<i64>,
    files: Lane,
    states: Lane,
    bundles: Arc<Semaphore>,
}

impl Default for Uploads {
    fn default() -> Self {
        Self {
            jobs: Keyed::new(1),
            files: Lane::new(MAX_UPLOADS, MAX_OWN_UPLOADS),
            states: Lane::new(MAX_STATE_UPLOADS, MAX_OWN_STATE_UPLOADS),
            bundles: Arc::new(Semaphore::new(MAX_BUNDLES)),
        }
    }
}

impl Uploads {
    /// Waits until a bundle may be checked. Its manifest alone can take 200 MiB of memory.
    pub(crate) async fn check_bundle(&self) -> OwnedSemaphorePermit {
        acquire(self.bundles.clone()).await
    }
}

/// How long an upload that has sent `written` bytes in `elapsed` may take for the next ones.
fn upload_patience(elapsed: Duration, written: u64) -> Duration {
    let earned = UPLOAD_IDLE + Duration::from_secs(written / UPLOAD_SPEED);
    let left = earned.min(UPLOAD_LIMIT).saturating_sub(elapsed);
    left.min(UPLOAD_IDLE)
}

/// Writes `body` to `path`, at most `max` bytes.
async fn save_body(body: Body, path: &Path, max: u64) -> Result<(), Response> {
    let mut file = tokio::fs::File::create(path).await.map_err(internal)?;
    let mut written = 0;
    let mut stream = body.into_data_stream();
    let started = tokio::time::Instant::now();
    loop {
        let wait = upload_patience(started.elapsed(), written);
        let chunk = tokio::time::timeout(wait, stream.next()).await;
        let chunk = chunk.map_err(|_| {
            json_error(
                StatusCode::REQUEST_TIMEOUT,
                "upload_too_slow",
                "The upload stalled or took too long",
            )
        })?;
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|error| {
            bad_request(
                "stream_error",
                format!("Failed to read the upload: {error}"),
            )
        })?;
        written += chunk.len() as u64;
        if written > max {
            return Err(json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "upload_too_large",
                format!("The upload exceeds {max} bytes"),
            ));
        }
        file.write_all(&chunk).await.map_err(internal)?;
    }
    file.flush().await.map_err(internal)
}

pub(super) fn upload_dir(state: &AppState, job: &Job) -> PathBuf {
    ProjectFiles::RunnerUploads
        .dir(&state.data_dir, &job.project_id)
        .join(format!("{}-{}", job.id, job.attempt))
}

/// The kind of a file and the lease it is for, if that job reads or writes (`upload`) such files.
async fn file_request(
    state: &AppState,
    headers: &HeaderMap,
    job_id: &str,
    kind: &str,
    name: &str,
    upload: bool,
) -> Result<(Lease, RunnerFileKind), Response> {
    let lease = active_lease(&state.db, headers, job_id).await?;
    let job = &lease.job;
    let Some(kind) = RunnerFileKind::parse(kind).filter(|_| is_file_name(name)) else {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "file_not_found",
            "There are no such files",
        ));
    };
    // The closure of an effect runs with secrets later, so only who may have those may write it. The same
    // runners may say what production shows or runs. A preview may come from any runner, but gets no secrets
    // then (`site_deployments.trusted_build`).
    let needs_trust = match kind {
        RunnerFileKind::EffectClosure | RunnerFileKind::EffectState => true,
        RunnerFileKind::Site => job.kind != JobKind::Proposal,
        RunnerFileKind::Scip | RunnerFileKind::ReproNar => false,
    };
    let allowed = match (kind, upload) {
        (RunnerFileKind::EffectClosure, true) => job.builds_bookmark(),
        (RunnerFileKind::EffectClosure, false) => job.kind == JobKind::Effect,
        (RunnerFileKind::EffectState, true) => job.kind == JobKind::Effect,
        (RunnerFileKind::EffectState, false) => {
            job.kind == JobKind::Effect
                || (job.kind == JobKind::Scratch
                    && ci_effects::scratch_requester(state, job.id)
                        .await
                        .map_err(internal)?
                        .is_some())
        }
        (RunnerFileKind::Scip, true) => job.kind == JobKind::Trunk,
        (RunnerFileKind::Site, true) => {
            matches!(job.kind, JobKind::Trunk | JobKind::Proposal)
        }
        (RunnerFileKind::ReproNar, true) => job.kind == JobKind::Reproducibility,
        (RunnerFileKind::Scip | RunnerFileKind::ReproNar | RunnerFileKind::Site, false) => false,
    };
    let trusted = !needs_trust
        || ci_runners::is_trusted(&state.db, &lease.runner, &job.project_id)
            .await
            .map_err(internal)?;
    if !allowed || !trusted {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "file_forbidden",
            "This job has no access to such files",
        ));
    }
    Ok((lease, kind))
}

/// How many bytes of `kind` one job may upload.
fn upload_quota(kind: RunnerFileKind) -> u64 {
    match kind {
        RunnerFileKind::EffectClosure => 4 * kind.max_bytes(),
        RunnerFileKind::Scip => 2 * kind.max_bytes(),
        RunnerFileKind::ReproNar => JobLimits::default().rebuild_nar_bytes,
        RunnerFileKind::EffectState => u64::MAX,
        RunnerFileKind::Site => kind.max_bytes(),
    }
}

/// `PUT /api/v1/runner/jobs/{id}/files/{kind}/{name}`
pub async fn handle_put_file(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    kind: &str,
    name: &str,
    body: Body,
) -> Answer {
    let (lease, file_kind) = file_request(state, &headers, job_id, kind, name, true).await?;
    let uploads = &state.runner_hub.uploads;
    let _job = acquire(uploads.jobs.of(lease.job.id)).await;
    let lane = match file_kind {
        RunnerFileKind::EffectState => &uploads.states,
        _ => &uploads.files,
    };
    let permit = lane.receive(&lease).await;
    let dir = lease.uploads(state).join(file_kind.as_str());
    let staged = async {
        tokio::fs::create_dir_all(&dir).await?;
        let mut used = 0;
        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            // The runner sends a file again if it got no answer.
            if entry
                .file_name()
                .to_str()
                .is_some_and(|file| file != name && is_file_name(file))
            {
                used += entry.metadata().await?.len();
            }
        }
        let file = tempfile::NamedTempFile::new_in(&dir)?.into_temp_path();
        std::io::Result::Ok((used, file))
    };
    let (used, file) = staged.await.map_err(internal)?;
    let max = file_kind
        .max_bytes()
        .min(upload_quota(file_kind).saturating_sub(used));
    save_body(body, &file, max).await?;
    drop(permit);
    // It may have taken long.
    file_request(state, &headers, job_id, kind, name, true).await?;
    if file_kind == RunnerFileKind::EffectState {
        // At once: the effect may have deployed what the file describes, even if it fails later.
        ci_effects::write_effect_state(&state.data_dir, &lease.job.project_id, name, &file)
            .await
            .map_err(|error| bad_request("bad_state", error))?;
    } else {
        file.persist(dir.join(name)).map_err(internal)?;
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `GET /api/v1/runner/jobs/{id}/files/{kind}/{name}`
pub async fn handle_get_file(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    kind: &str,
    name: &str,
) -> Answer {
    let (lease, kind) = file_request(state, &headers, job_id, kind, name, false).await?;
    let job = &lease.job;
    let body = match kind {
        RunnerFileKind::EffectClosure => {
            // That of its own effect, whatever `name` says.
            match ci_effects::closure_of(state, job).await.map_err(internal)? {
                Some(file) => Some(file_body(
                    tokio::fs::File::open(file).await.map_err(internal)?,
                )),
                None => None,
            }
        }
        RunnerFileKind::EffectState => {
            ci_effects::read_effect_state(&state.data_dir, &job.project_id, name)
                .await
                .map_err(|error| bad_request("bad_state", error))?
                .map(Body::from)
        }
        RunnerFileKind::Scip | RunnerFileKind::ReproNar | RunnerFileKind::Site => None,
    };
    let body = body.ok_or_else(|| {
        json_error(
            StatusCode::NOT_FOUND,
            "file_not_found",
            "There is no such file",
        )
    })?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], body).into_response())
}

/// The contents of `file`, read as the client takes them.
pub(crate) fn file_body(file: tokio::fs::File) -> Body {
    use tokio::io::AsyncReadExt as _;
    Body::from_stream(futures::stream::try_unfold(file, |mut file| async move {
        let mut chunk = bytes::BytesMut::with_capacity(64 << 10);
        let read = file.read_buf(&mut chunk).await?;
        std::io::Result::Ok((read > 0).then(|| (chunk.freeze(), file)))
    }))
}

/// `POST /api/v1/runner/jobs/{id}/artifacts`
pub async fn handle_artifacts(
    state: &AppState,
    headers: HeaderMap,
    job_id: &str,
    body: Body,
) -> Answer {
    let lease = active_lease(&state.db, &headers, job_id).await?;
    if !lease.job.kind.publishes() {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "artifacts_forbidden",
            "Only jobs of trunk may publish artifacts to the project binary cache",
        ));
    }
    let snapshot = open_snapshot(state, &lease.job.project_id).await?;
    let limits = &state.runner_hub.uploads;
    let _job = acquire(limits.jobs.of(lease.job.id)).await;
    let permit = limits.files.receive(&lease).await;
    let uploads = lease.uploads(state);
    let file = async {
        tokio::fs::create_dir_all(&uploads).await?;
        tempfile::NamedTempFile::new_in(&uploads)
    };
    let file = file.await.map_err(internal)?;
    save_body(body, file.path(), MAX_ARTIFACT_BYTES).await?;
    drop(permit);
    let _bundle = limits.check_bundle().await;
    // Host-side strict validation of every NAR hash, size, store path, and reference.
    let bundle = match tokio::task::spawn_blocking(move || Bundle::open(file.reopen()?)).await {
        Ok(Ok(bundle)) => Arc::new(bundle),
        Ok(Err(error)) => {
            return Err(bad_request(
                "invalid_bundle",
                format!("NAR export bundle rejected: {error:#}"),
            ));
        }
        Err(err) => return Err(internal(err)),
    };
    // All of this may have taken long.
    active_lease(&state.db, &headers, job_id).await?;
    let total = bundle.count() as u64;
    let (log, published) = ci_cache::publish_bundle(snapshot.project(), bundle).await;
    let count = published.len() as u64;
    remember_published(&uploads, published)
        .await
        .map_err(internal)?;
    json_ok(&ArtifactUploadResponse {
        published: count,
        total,
        log,
    })
}

/// What `/artifacts` published for the job with the upload directory `uploads`.
pub(super) async fn read_published(uploads: &Path) -> anyhow::Result<Vec<Published>> {
    match tokio::fs::read(uploads.join(PUBLISHED)).await {
        Ok(json) => Ok(serde_json::from_slice(&json)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// On disk, because a job outlives a restart of this server.
async fn remember_published(uploads: &Path, published: Vec<Published>) -> anyhow::Result<()> {
    let mut all = read_published(uploads).await?;
    // The runner sends an export again if it got no answer.
    all.retain(|known| {
        published
            .iter()
            .all(|new| new.store_path != known.store_path)
    });
    all.extend(published);
    let staged = uploads.join("published.new");
    tokio::fs::write(&staged, serde_json::to_vec(&all)?).await?;
    tokio::fs::rename(staged, uploads.join(PUBLISHED)).await?;
    Ok(())
}

/// What the runner uploaded for a build of a bookmark that passed.
pub(super) async fn uploaded_artifacts(
    state: &AppState,
    lease: &Lease,
    project: &Project,
    manifest: &Manifest,
    req: &CompleteRequest,
    uploads: &Path,
) -> anyhow::Result<TrunkArtifacts> {
    let plan = plan(state, lease, project, manifest).await?;
    let mut artifacts = TrunkArtifacts {
        published: read_published(uploads).await?,
        ..TrunkArtifacts::default()
    };
    let effects = uploads.join(RunnerFileKind::EffectClosure.as_str());
    for derivation in plan.effects {
        let name = derivation_file_name(&derivation).context("An effect has a bad derivation")?;
        let file = effects.join(name);
        // A server that stopped after it staged the closure, and before it stored the end of the job, gets
        // the result again.
        let (data, project, commit) =
            (&state.data_dir, &lease.job.project_id, &lease.job.commit_id);
        let staged = ci_effects::effect_closure_file(data, project, commit, &derivation)?;
        ensure!(
            tokio::fs::try_exists(&file).await? || tokio::fs::try_exists(staged).await?,
            "The runner did not send the inputs of the effect {derivation}"
        );
        artifacts.effects.push((derivation, file));
    }
    let indices = uploads.join(RunnerFileKind::Scip.as_str());
    for build in plan.scip {
        let file = indices.join(&build.name);
        let index = if tokio::fs::try_exists(&file).await? {
            Ok(file)
        } else {
            let error = req.scip_errors.get(&build.name).cloned();
            Err(error.unwrap_or_else(|| "The runner sent no index".to_owned()))
        };
        artifacts.scip.push(ScipResult { build, index });
    }
    artifacts.site = uploaded_site(req, uploads);
    Ok(artifacts)
}

/// What the runner says became of the site or app, and where its file is.
pub(super) fn uploaded_site(
    req: &CompleteRequest,
    uploads: &Path,
) -> Option<(SiteExport, PathBuf)> {
    let site = uploads.join(RunnerFileKind::Site.as_str()).join(SITE_FILE);
    req.site.clone().map(|export| (export, site))
}

pub(super) async fn remove_uploads(state: &AppState, job: &Job) {
    let dir = upload_dir(state, job);
    match tokio::fs::remove_dir_all(&dir).await {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(path = %dir.display(), %error, "could not delete the uploads of a job");
        }
        _ => {}
    }
}

/// Deletes uploads of jobs that no runner has any more, which a server that stopped left.
pub(super) async fn sweep_uploads(state: &AppState) -> anyhow::Result<()> {
    let running = "SELECT id || '-' || attempt FROM sandbox_jobs
                   WHERE status = 'running' AND runner_id IS NOT NULL";
    let running: HashSet<String> = column(&state.db, running, []).await?;
    let root = ProjectFiles::RunnerUploads.root(&state.data_dir);
    tokio::task::spawn_blocking(move || {
        let projects = match std::fs::read_dir(root) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            projects => projects?,
        };
        for project in projects {
            for job in std::fs::read_dir(project?.path())? {
                let job = job?;
                if !job
                    .file_name()
                    .to_str()
                    .is_some_and(|name| running.contains(name))
                {
                    std::fs::remove_dir_all(job.path())?;
                }
            }
        }
        Ok(())
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_trickle_does_not_hold_a_place() {
        let patience = |secs, written| upload_patience(Duration::from_secs(secs), written);
        assert_eq!(patience(0, 0), UPLOAD_IDLE);
        // A byte a second is over after a minute, however long it goes on.
        assert_eq!(patience(60, 60), Duration::ZERO);
        // A slow connection that keeps up may go on, and one that stalls may not use up its credit.
        assert_eq!(patience(600, 600 * UPLOAD_SPEED), UPLOAD_IDLE);
        assert_eq!(patience(10, 1 << 30), UPLOAD_IDLE);
        assert_eq!(patience(1800, 2 << 30), Duration::ZERO);
    }
}
