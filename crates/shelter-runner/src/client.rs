//! Typed HTTP client for `shelter-runner` talking to `shelter-server` (`/api/v1/runner/*`).

use std::time::Duration;

use anyhow::{Context as _, bail};
use reqwest::{Client, StatusCode};
use shelter_proto::runner::{
    ArtifactUploadResponse, ClaimedJob, CompleteRequest, CompleteResponse, HeartbeatRequest,
    HeartbeatResponse, PinnedTreeRef, PollRequest, ProgressRequest, ProgressResponse,
    RUNNER_API_PREFIX, SshCertRequest, SshCertResponse,
};

/// Pull-only HTTPS client from `shelter-runner` to `shelter-server`.
#[derive(Clone)]
pub struct RunnerClient {
    http: Client,
    base_url: String,
    runner_token: String,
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

    /// Long-polls `POST /api/v1/runner/poll` for a matching queued job.
    pub async fn poll(&self, req: &PollRequest) -> anyhow::Result<Option<ClaimedJob>> {
        let url = format!("{}{RUNNER_API_PREFIX}/poll", self.base_url);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(&self.runner_token)
            .timeout(Duration::from_secs(45))
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        match resp.status() {
            StatusCode::NO_CONTENT => Ok(None),
            StatusCode::OK => {
                let job = resp.json::<ClaimedJob>().await.context("decode ClaimedJob")?;
                Ok(Some(job))
            }
            status => {
                let text = resp.text().await.unwrap_or_default();
                bail!("poll failed with HTTP {status}: {text}");
            }
        }
    }

    /// Downloads the deterministic `.tar.gz` commit checkout for a leased job.
    pub async fn download_source(&self, job: &ClaimedJob) -> anyhow::Result<Vec<u8>> {
        let url = if job.source_url.starts_with("http://") || job.source_url.starts_with("https://")
        {
            job.source_url.clone()
        } else {
            format!("{}{}", self.base_url, job.source_url)
        };
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&job.lease_token)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("source download failed with HTTP {status}: {text}");
        }
        let bytes = resp.bytes().await.context("read source archive body")?;
        Ok(bytes.to_vec())
    }

    /// Downloads a Shelter-hosted pinned tree `.tar.gz` archive on the job's lease token.
    pub async fn download_pinned_tree(
        &self,
        job: &ClaimedJob,
        tree: &PinnedTreeRef,
    ) -> anyhow::Result<Vec<u8>> {
        let url = if tree.url.starts_with("http://") || tree.url.starts_with("https://") {
            tree.url.clone()
        } else {
            format!("{}{}", self.base_url, tree.url)
        };
        let resp = self
            .http
            .get(&url)
            .bearer_auth(&job.lease_token)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .with_context(|| format!("GET {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("pinned tree download failed with HTTP {status}: {text}");
        }
        let bytes = resp.bytes().await.context("read pinned tree archive body")?;
        Ok(bytes.to_vec())
    }

    /// Requests a single-use short-lived OpenSSH user certificate for an active `effect` job.
    pub async fn request_ssh_cert(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &SshCertRequest,
    ) -> anyhow::Result<SshCertResponse> {
        let url = format!(
            "{}{RUNNER_API_PREFIX}/jobs/{job_id}/ssh-cert",
            self.base_url
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(lease_token)
            .timeout(Duration::from_secs(15))
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("ssh-cert failed with HTTP {status}: {text}");
        }
        resp.json().await.context("decode SshCertResponse")
    }

    /// Extends a running job's lease and checks whether the server cancelled it.
    pub async fn heartbeat(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &HeartbeatRequest,
    ) -> anyhow::Result<HeartbeatResponse> {
        let url = format!(
            "{}{RUNNER_API_PREFIX}/jobs/{job_id}/heartbeat",
            self.base_url
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(lease_token)
            .timeout(Duration::from_secs(15))
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("heartbeat failed with HTTP {status}: {text}");
        }
        resp.json().await.context("decode HeartbeatResponse")
    }

    /// Pushes incremental log output and optional build graph JSON into Shelter's live SSE feed.
    pub async fn progress(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &ProgressRequest,
    ) -> anyhow::Result<ProgressResponse> {
        let url = format!(
            "{}{RUNNER_API_PREFIX}/jobs/{job_id}/progress",
            self.base_url
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(lease_token)
            .timeout(Duration::from_secs(15))
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("progress failed with HTTP {status}: {text}");
        }
        resp.json().await.context("decode ProgressResponse")
    }

    /// Uploads a raw NAR export tar file for a trunk job so Shelter validates and signs it.
    pub async fn upload_artifacts(
        &self,
        job_id: &str,
        lease_token: &str,
        file: tokio::fs::File,
    ) -> anyhow::Result<ArtifactUploadResponse> {
        let url = format!(
            "{}{RUNNER_API_PREFIX}/jobs/{job_id}/artifacts",
            self.base_url
        );
        let len = file
            .metadata()
            .await
            .context("stat NAR export bundle")?
            .len();
        let body = reqwest::Body::from(file);
        let resp = self
            .http
            .post(&url)
            .bearer_auth(lease_token)
            .header(reqwest::header::CONTENT_TYPE, "application/x-tar")
            .header(reqwest::header::CONTENT_LENGTH, len)
            .timeout(Duration::from_secs(600))
            .body(body)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("artifact upload failed with HTTP {status}: {text}");
        }
        resp.json().await.context("decode ArtifactUploadResponse")
    }

    /// Reports the final status, manifest, report, graph, and log tail for a leased job.
    pub async fn complete(
        &self,
        job_id: &str,
        lease_token: &str,
        req: &CompleteRequest,
    ) -> anyhow::Result<CompleteResponse> {
        let url = format!(
            "{}{RUNNER_API_PREFIX}/jobs/{job_id}/complete",
            self.base_url
        );
        let resp = self
            .http
            .post(&url)
            .bearer_auth(lease_token)
            .timeout(Duration::from_secs(30))
            .json(req)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            bail!("complete failed with HTTP {status}: {text}");
        }
        resp.json().await.context("decode CompleteResponse")
    }
}
