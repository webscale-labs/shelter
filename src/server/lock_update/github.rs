//! Reads repositories on GitHub: the REST API for commits, and tarballs for their files.

use std::collections::HashSet;
use std::io::Seek as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use chrono::DateTime;
use parking_lot::Mutex;
use serde_json::Value as JsonValue;
use shelter_proto::pins::{valid_rev, valid_slug};
use tokio::io::AsyncWriteExt as _;

use super::source_tree::{FetchedSource, HASHES, Tree};

/// Maximum compressed tarball download size (128 MiB).
const MAX_TARBALL_DOWNLOAD: usize = 128 << 20;

/// Resolved latest commit metadata for an upstream repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedCommit {
    pub rev: String,
    pub last_modified: i64,
}

/// What an update asks other hosts. Tests answer it themselves.
#[async_trait]
pub(super) trait UpstreamResolver: Send + Sync {
    async fn resolve_github(
        &self,
        owner: &str,
        repo: &str,
        ref_name: Option<&str>,
    ) -> anyhow::Result<ResolvedCommit>;

    async fn fetch_github(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<FetchedSource>;
}

pub(super) struct GitHub {
    client: reqwest::Client,
    api_base: String,
    codeload_base: String,
    /// For a higher rate limit. It serves the updates of every project, so it never gets anyone a
    /// repository that is private.
    github_token: Option<String>,
    /// The repositories that everyone can read.
    public: Mutex<HashSet<String>>,
    /// Where the files of a source go while they are hashed.
    spool: PathBuf,
}

impl GitHub {
    pub(super) fn new(spool: &Path) -> Self {
        let client = reqwest::Client::builder()
            .user_agent("shelter-lock-updater/0.1")
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let github_token = std::env::var("SHELTER_GITHUB_TOKEN")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            client,
            api_base: "https://api.github.com".to_owned(),
            codeload_base: "https://codeload.github.com".to_owned(),
            github_token,
            public: Mutex::default(),
            spool: spool.to_owned(),
        }
    }

    async fn api(&self, path: &str, token: Option<&str>) -> anyhow::Result<reqwest::Response> {
        let request = self.client.get(format!("{}/repos/{path}", self.api_base));
        let mut request = request.header("Accept", "application/vnd.github+json");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        Ok(request.send().await?)
    }

    /// The token for a repository, if there is one. A private repository is an error, the same as for
    /// one that doesn't exist: whoever locks it must not learn that the server can read it.
    async fn token_for(&self, owner: &str, repo: &str) -> anyhow::Result<Option<&str>> {
        #[derive(serde::Deserialize)]
        struct Repository {
            private: bool,
        }
        let Some(token) = self.github_token.as_deref() else {
            return Ok(None);
        };
        let name = format!("{owner}/{repo}").to_lowercase();
        if self.public.lock().contains(&name) {
            return Ok(Some(token));
        }
        let response = self.api(&name, Some(token)).await;
        let response =
            response.with_context(|| format!("GitHub API request failed for {owner}/{repo}"))?;
        let mut status = response.status();
        if status.is_success() {
            let found: Repository = (response.json().await).context("invalid JSON from GitHub")?;
            if !found.private {
                self.public.lock().insert(name);
                return Ok(Some(token));
            }
            status = reqwest::StatusCode::NOT_FOUND;
        }
        bail!("GitHub API returned {status} for {owner}/{repo}")
    }
}

#[async_trait]
impl UpstreamResolver for GitHub {
    async fn resolve_github(
        &self,
        owner: &str,
        repo: &str,
        ref_name: Option<&str>,
    ) -> anyhow::Result<ResolvedCommit> {
        ensure!(
            valid_slug(owner) && valid_slug(repo),
            "invalid GitHub repository {owner}/{repo}"
        );
        let commits = match ref_name {
            Some(r) if !r.trim().is_empty() => {
                let encoded = percent_encoding::utf8_percent_encode(
                    r.trim(),
                    percent_encoding::NON_ALPHANUMERIC,
                );
                format!("{owner}/{repo}/commits/{encoded}")
            }
            _ => format!("{owner}/{repo}/commits?per_page=1"),
        };
        let token = self.token_for(owner, repo).await?;
        let resp = (self.api(&commits, token).await)
            .with_context(|| format!("GitHub API request failed for {owner}/{repo}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("GitHub API returned {status} for {owner}/{repo}");
        }
        let body: JsonValue = resp
            .json()
            .await
            .context("invalid JSON from GitHub commits API")?;
        let commit = match &body {
            JsonValue::Array(commits) => {
                commits.first().context("GitHub commits list was empty")?
            }
            commit => commit,
        };
        let rev = commit
            .get("sha")
            .and_then(JsonValue::as_str)
            .context("GitHub commit payload missing sha")?;
        ensure!(valid_rev(rev), "unexpected commit sha {rev:?} from GitHub");
        let date_str = commit
            .pointer("/commit/committer/date")
            .or_else(|| commit.pointer("/commit/author/date"))
            .and_then(JsonValue::as_str);
        let last_modified = date_str
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.timestamp())
            .context("GitHub commit payload missing its date")?;
        Ok(ResolvedCommit {
            rev: rev.to_owned(),
            last_modified,
        })
    }

    async fn fetch_github(
        &self,
        owner: &str,
        repo: &str,
        rev: &str,
    ) -> anyhow::Result<FetchedSource> {
        ensure!(
            valid_slug(owner) && valid_slug(repo) && valid_rev(rev),
            "invalid GitHub tarball coordinates {owner}/{repo}@{rev}"
        );
        let url = format!("{}/{owner}/{repo}/tar.gz/{rev}", self.codeload_base);
        // Without the token, which only private repositories would need.
        let mut resp = (self.client.get(&url))
            .send()
            .await
            .with_context(|| format!("failed downloading tarball for {owner}/{repo}@{rev}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("codeload returned {status} for {owner}/{repo}@{rev}");
        }
        let _permit = HASHES.acquire().await?;
        let mut compressed = tokio::fs::File::from_std(tempfile::tempfile_in(&self.spool)?);
        let mut size = 0;
        while let Some(chunk) = resp.chunk().await? {
            size += chunk.len();
            ensure!(
                size <= MAX_TARBALL_DOWNLOAD,
                "tarball for {owner}/{repo}@{rev} exceeds {MAX_TARBALL_DOWNLOAD} bytes"
            );
            compressed.write_all(&chunk).await?;
        }
        compressed.flush().await?;
        let mut compressed = compressed.into_std().await;
        let spool = tempfile::tempfile_in(&self.spool)?;
        tokio::task::spawn_blocking(move || {
            compressed.rewind()?;
            Tree::from_tar_gz(compressed, spool)?.source()
        })
        .await
        .context("NAR hashing task failed")?
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn the_token_reads_no_private_repository() {
        use treat::axum::http::{HeaderMap, StatusCode, Uri};
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let log = seen.clone();
        let answer = move |uri: Uri, headers: HeaderMap| async move {
            let path = uri.path().to_owned();
            log.lock()
                .push((path.clone(), headers.contains_key("authorization")));
            let commit = serde_json::json!({
                "sha": "2".repeat(40), "commit": { "committer": { "date": "2026-01-01T00:00:00Z" } },
            });
            match path.as_str() {
                "/repos/o/open" => (StatusCode::OK, r#"{"private":false}"#.to_owned()),
                "/repos/o/secret" => (StatusCode::OK, r#"{"private":true}"#.to_owned()),
                "/repos/o/open/commits" | "/repos/o/secret/commits" => {
                    (StatusCode::OK, serde_json::json!([commit]).to_string())
                }
                _ => (StatusCode::NOT_FOUND, String::new()),
            }
        };
        let app = treat::axum::Router::new().fallback(answer);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { treat::axum::serve(listener, app).await });
        let spool = shelter_testing::temp_dir();
        let resolver = GitHub {
            api_base: base.clone(),
            codeload_base: base,
            github_token: Some("t".into()),
            ..GitHub::new(spool.path())
        };
        for _ in 0..2 {
            let found = resolver.resolve_github("o", "open", None).await.unwrap();
            assert_eq!(found.rev, "2".repeat(40));
        }
        let error = async |repo: &str| {
            let error = resolver.resolve_github("o", repo, None).await.unwrap_err();
            error.to_string().replace(repo, "")
        };
        assert_eq!(error("secret").await, error("nothing").await);
        let rev = "2".repeat(40);
        assert!(resolver.fetch_github("o", "secret", &rev).await.is_err());
        server.abort();
        let seen = seen.lock().clone();
        assert!(
            !seen
                .iter()
                .any(|(path, _)| path == "/repos/o/secret/commits")
        );
        assert_eq!(
            seen.iter()
                .filter(|(path, _)| path == "/repos/o/open")
                .count(),
            1
        );
        let tarball = seen.iter().find(|(path, _)| path.contains("tar.gz"));
        assert!(!tarball.unwrap().1, "the download has the token");
    }
}
