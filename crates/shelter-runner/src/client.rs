//! Typed HTTP client for `shelter-runner` talking to `shelter-server` (`/api/v1/runner/*`).

use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;
use futures::StreamExt as _;
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use shelter_proto::runner::{
    ArtifactUploadResponse, BuildPlan, ClaimedJob, CompleteRequest, CompleteResponse,
    HeartbeatRequest, HeartbeatResponse, PinnedTreeRef, PlanRequest, PollAnswer, PollRequest,
    ProgressRequest, ProgressResponse, RUNNER_API_PREFIX, RunnerFileKind, SshCertRequest,
    SshCertResponse,
};
use tokio::io::AsyncWriteExt as _;

/// For small requests.
const SHORT: Duration = Duration::from_secs(15);
/// For the server to export a commit.
const DOWNLOAD: Duration = Duration::from_secs(120);
/// For files of up to some gigabytes.
const TRANSFER: Duration = Duration::from_secs(1800);
/// For the server to store what a job made.
const COMPLETE: Duration = Duration::from_secs(300);

/// The server answered, but not with success.
#[derive(Debug)]
pub struct Refused {
    pub status: StatusCode,
    body: String,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let body: String = self.body.chars().take(2_000).collect();
        write!(f, "HTTP {}: {body}", self.status)
    }
}

impl std::error::Error for Refused {}

/// The status of the server's answer, if `error` is about one.
pub fn refused_status(error: &anyhow::Error) -> Option<StatusCode> {
    error
        .downcast_ref::<Refused>()
        .map(|refused| refused.status)
}

/// Pull-only HTTPS client from `shelter-runner` to `shelter-server`.
#[derive(Clone)]
pub struct RunnerClient {
    http: Client,
    base_url: String,
    runner_token: String,
}

/// Sends `request`, which does `what`, and gives a successful answer.
async fn send(request: RequestBuilder, what: &str) -> anyhow::Result<Response> {
    let answer = request.send().await.with_context(|| what.to_owned())?;
    if answer.status().is_success() {
        return Ok(answer);
    }
    let status = answer.status();
    let body = answer.text().await.unwrap_or_default();
    Err(anyhow::Error::new(Refused { status, body }).context(what.to_owned()))
}

impl RunnerClient {
    pub fn new(server_url: &str, runner_token: String) -> anyhow::Result<Self> {
        let base_url = server_url.trim_end_matches('/').to_owned();
        let http = Client::builder()
            .user_agent(concat!("shelter-runner/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(15))
            .build()
            .context("build reqwest HTTP client")?;
        Ok(Self {
            http,
            base_url,
            runner_token,
        })
    }

    /// The URL of `path` below the job, whose lease token authorizes every request about it.
    fn job_url(&self, job_id: &str, path: &str) -> String {
        format!("{}{RUNNER_API_PREFIX}/jobs/{job_id}/{path}", self.base_url)
    }

    /// Posts `body` to `path` of a job and decodes the answer.
    async fn post<T: DeserializeOwned>(
        &self,
        job_id: &str,
        lease_token: &str,
        path: &str,
        body: &impl Serialize,
        timeout: Duration,
    ) -> anyhow::Result<T> {
        let request = self
            .http
            .post(self.job_url(job_id, path))
            .bearer_auth(lease_token)
            .timeout(timeout)
            .json(body);
        send(request, &format!("POST {path}"))
            .await?
            .json()
            .await
            .with_context(|| format!("decode the answer to {path}"))
    }

    /// Long-polls `POST /api/v1/runner/poll` for something to do.
    pub async fn poll(&self, req: &PollRequest) -> anyhow::Result<Option<PollAnswer>> {
        let request = self
            .http
            .post(format!("{}{RUNNER_API_PREFIX}/poll", self.base_url))
            .bearer_auth(&self.runner_token)
            .timeout(Duration::from_secs(45))
            .json(req);
        let answer = send(request, "poll for a job").await?;
        if answer.status() == StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let answer = answer.json().await;
        Ok(Some(answer.context(
            "decode the answer to a poll; a runner must not be newer than its server",
        )?))
    }

    async fn download(&self, job: &ClaimedJob, url: &str, what: &str) -> anyhow::Result<Vec<u8>> {
        let url = if url.starts_with("http://") || url.starts_with("https://") {
            url.to_owned()
        } else {
            format!("{}{url}", self.base_url)
        };
        let request = self
            .http
            .get(url)
            .bearer_auth(&job.lease_token)
            .timeout(DOWNLOAD);
        let bytes = send(request, what).await?.bytes().await;
        Ok(bytes.with_context(|| what.to_owned())?.to_vec())
    }

    /// Downloads the deterministic `.tar.gz` commit checkout for a leased job.
    pub async fn download_source(&self, job: &ClaimedJob) -> anyhow::Result<Vec<u8>> {
        self.download(job, &job.source_url, "download the commit")
            .await
    }

    /// Downloads a Shelter-hosted pinned tree `.tar.gz` archive on the job's lease token.
    pub async fn download_pinned_tree(
        &self,
        job: &ClaimedJob,
        tree: &PinnedTreeRef,
    ) -> anyhow::Result<Vec<u8>> {
        self.download(job, &tree.url, "download a pinned Shelter input")
            .await
    }

    /// Asks what to build, now that the manifest is known.
    pub async fn plan(&self, job: &ClaimedJob, manifest_json: &str) -> anyhow::Result<BuildPlan> {
        let request = PlanRequest {
            manifest_json: manifest_json.to_owned(),
        };
        self.post(&job.job_id, &job.lease_token, "plan", &request, SHORT)
            .await
    }

    /// Requests a single-use short-lived OpenSSH user certificate for an active `effect` job.
    pub async fn request_ssh_cert(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &SshCertRequest,
    ) -> anyhow::Result<SshCertResponse> {
        self.post(job_id, lease_token, "ssh-cert", req, SHORT).await
    }

    /// Extends a running job's lease and checks whether the server cancelled it.
    pub async fn heartbeat(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &HeartbeatRequest,
    ) -> anyhow::Result<HeartbeatResponse> {
        self.post(job_id, lease_token, "heartbeat", req, SHORT)
            .await
    }

    /// Pushes incremental log output and optional build graph JSON into Shelter's live SSE feed.
    pub async fn progress(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &ProgressRequest,
    ) -> anyhow::Result<ProgressResponse> {
        self.post(job_id, lease_token, "progress", req, SHORT).await
    }

    /// Uploads a raw NAR export tar file for a trunk job so Shelter validates and signs it.
    pub async fn upload_artifacts(
        &self,
        job: &ClaimedJob,
        file: &Path,
    ) -> anyhow::Result<ArtifactUploadResponse> {
        let (body, len) = file_body(file).await?;
        let request = self
            .http
            .post(self.job_url(&job.job_id, "artifacts"))
            .bearer_auth(&job.lease_token)
            .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
            .header(reqwest::header::CONTENT_LENGTH, len)
            .timeout(TRANSFER)
            .body(body);
        send(request, "upload the build")
            .await?
            .json()
            .await
            .context("decode ArtifactUploadResponse")
    }

    /// Uploads the contents of `file` as the job's file `name` of this `kind`.
    pub async fn upload_file(
        &self,
        job: &ClaimedJob,
        kind: RunnerFileKind,
        name: &str,
        file: &Path,
    ) -> anyhow::Result<()> {
        let (body, len) = file_body(file).await?;
        let request = self
            .http
            .put(self.job_url(&job.job_id, &format!("files/{}/{name}", kind.as_str())))
            .bearer_auth(&job.lease_token)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .timeout(TRANSFER)
            .body(body);
        send(request, &format!("upload {} {name}", kind.as_str())).await?;
        Ok(())
    }

    /// Writes the job's file `name` of this `kind` to `target`. Gives whether there is one.
    pub async fn download_file(
        &self,
        job: &ClaimedJob,
        kind: RunnerFileKind,
        name: &str,
        target: &Path,
    ) -> anyhow::Result<bool> {
        let what = format!("download {} {name}", kind.as_str());
        let request = self
            .http
            .get(self.job_url(&job.job_id, &format!("files/{}/{name}", kind.as_str())))
            .bearer_auth(&job.lease_token)
            .timeout(TRANSFER);
        let answer = match send(request, &what).await {
            Err(error) if refused_status(&error) == Some(StatusCode::NOT_FOUND) => {
                return Ok(false);
            }
            answer => answer?,
        };
        let mut file = tokio::fs::File::create(target).await?;
        let mut body = answer.bytes_stream();
        let mut size = 0u64;
        while let Some(chunk) = body.next().await {
            let chunk = chunk.with_context(|| what.clone())?;
            size += chunk.len() as u64;
            anyhow::ensure!(size <= kind.max_bytes(), "{what}: it is too large");
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        Ok(true)
    }

    /// Reports the final status, manifest, report, graph, and log tail for a leased job.
    pub async fn complete(
        &self,
        job: &ClaimedJob,
        req: &CompleteRequest,
    ) -> anyhow::Result<CompleteResponse> {
        self.post(&job.job_id, &job.lease_token, "complete", req, COMPLETE)
            .await
    }
}

async fn file_body(path: &Path) -> anyhow::Result<(reqwest::Body, u64)> {
    let file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    Ok((reqwest::Body::from(file), len))
}
