//! Refreshes the vulnerability database ([`super::vuln_db`]) from the operator's feeds: pages of
//! the NVD API 2.0, OSV's `all.zip` exports, or single JSON documents.
//!
//! The database is replaced only when every feed was read to its end, so a failed or truncated
//! refresh leaves the last good one in place.

use std::io::{Read as _, Seek as _};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use futures::StreamExt as _;
use reqwest::{StatusCode, Url};

use super::background::Background;
use super::vuln_db::{self, Advisory, Document, VulnStore};

const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);
/// OSV's export of every ecosystem takes about 1 GiB.
const MAX_ZIP_BYTES: u64 = 4 << 30;
const MAX_JSON_BYTES: u64 = 64 << 20;
const MAX_ZIP_ENTRY_BYTES: u64 = 16 << 20;
/// What a zip may unpack to, in all.
const MAX_UNPACKED_BYTES: u64 = 32 << 30;
const MAX_PAGES: usize = 2_000;
const ATTEMPTS: u32 = 5;

/// Where the vulnerability database comes from.
#[derive(clap::Args, Clone)]
pub struct VulnFeedOptions {
    /// URLs that the vulnerability database for CVE reports is read from every day, separated by
    /// spaces: the NVD API 2.0 (`https://services.nvd.nist.gov/rest/json/cves/2.0`), an OSV export
    /// (`https://osv-vulnerabilities.storage.googleapis.com/PyPI/all.zip`), or a JSON document of
    /// either format. Without one, projects show "not scanned".
    #[arg(
        long,
        env = "SHELTER_VULN_FEED_URL",
        value_delimiter = ' ',
        value_name = "URL"
    )]
    vuln_feed_url: Vec<String>,

    /// API key for the NVD, which then answers faster. Only sent to `services.nvd.nist.gov`.
    #[arg(long, env = "SHELTER_NVD_API_KEY", hide_env_values = true)]
    nvd_api_key: Option<String>,
}

impl std::fmt::Debug for VulnFeedOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VulnFeedOptions")
            .field("vuln_feed_url", &self.vuln_feed_url)
            .finish_non_exhaustive()
    }
}

impl VulnFeedOptions {
    /// The configured feeds, or `None` without any.
    pub fn feeds(&self) -> anyhow::Result<Option<Feeds>> {
        let urls = self
            .vuln_feed_url
            .iter()
            .map(|url| url.trim())
            .filter(|url| !url.is_empty())
            .map(|url| {
                let parsed: Url = url
                    .parse()
                    .with_context(|| format!("SHELTER_VULN_FEED_URL: {url:?} is not a URL"))?;
                ensure!(
                    matches!(parsed.scheme(), "http" | "https"),
                    "SHELTER_VULN_FEED_URL: {url:?} is not an HTTP URL"
                );
                Ok(parsed)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let nvd_api_key = self
            .nvd_api_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned);
        Ok((!urls.is_empty()).then(|| Feeds {
            urls,
            // The NVD's limits are 5 requests in 30 seconds, or 50 with a key.
            pause: Duration::from_millis(if nvd_api_key.is_some() { 700 } else { 6_500 }),
            nvd_api_key,
        }))
    }
}

/// The feeds that together make the database.
pub struct Feeds {
    urls: Vec<Url>,
    nvd_api_key: Option<String>,
    /// Between two pages, and between attempts for one, growing with each.
    pause: Duration,
}

/// Refreshes the database now and then every day.
pub fn spawn_daily_refresh(background: &Background, store: Arc<VulnStore>, feeds: Feeds) {
    let feeds = Arc::new(feeds);
    let stopping = background.clone();
    background.every(REFRESH, move || {
        let (stopping, store, feeds) = (stopping.clone(), store.clone(), feeds.clone());
        async move {
            match stopping.until_stop(refresh(&store, &feeds)).await {
                Some(Ok(count)) => tracing::info!(count, "refreshed the vulnerability database"),
                Some(Err(error)) => tracing::warn!(
                    error = format_args!("{error:#}"),
                    "could not refresh the vulnerability database; keeping the last one"
                ),
                None => {}
            }
        }
    });
}

/// Reads every feed and replaces the database; gives its number of advisories.
pub(crate) async fn refresh(store: &VulnStore, feeds: &Feeds) -> anyhow::Result<usize> {
    let client = reqwest::Client::builder()
        .user_agent(concat!("shelter-server/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(120))
        .build()?;
    let dir = store.path().parent().context("no directory")?;
    std::fs::create_dir_all(dir)?;
    let mut advisories = Vec::new();
    for url in &feeds.urls {
        let read = read_feed(&client, feeds, dir, url).await;
        let read = read.with_context(|| format!("feed {url}"))?;
        ensure!(!read.is_empty(), "feed {url} has no usable advisories");
        advisories.extend(read);
    }
    let count = advisories.len();
    let path = store.path().to_owned();
    tokio::task::spawn_blocking(move || vuln_db::save(&path, &advisories)).await??;
    Ok(count)
}

async fn read_feed(
    client: &reqwest::Client,
    feeds: &Feeds,
    dir: &Path,
    url: &Url,
) -> anyhow::Result<Vec<Advisory>> {
    let first = parse(download(client, feeds, dir, url).await?).await?;
    let mut advisories = first.advisories;
    let Some(page) = first.page else {
        return Ok(advisories);
    };
    ensure!(
        page.start_index == 0,
        "the first page starts at {}",
        page.start_index
    );
    let mut read = first.records as u64;
    let mut total = page.total_results;
    let mut pages = 1;
    while read < total {
        ensure!(pages < MAX_PAGES, "more than {MAX_PAGES} pages");
        pages += 1;
        tokio::time::sleep(feeds.pause).await;
        let next = parse(download(client, feeds, dir, &page_url(url, read)).await?).await?;
        let page = next.page.context("a page without its position")?;
        ensure!(
            page.start_index == read && next.records > 0,
            "asked for the page at {read} of {total}, got {} records at {}",
            next.records,
            page.start_index
        );
        advisories.extend(next.advisories);
        read += next.records as u64;
        total = page.total_results;
    }
    Ok(advisories)
}

/// `url` with `start` as its `startIndex`.
fn page_url(url: &Url, start: u64) -> Url {
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "startIndex")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut next = url.clone();
    next.query_pairs_mut()
        .clear()
        .extend_pairs(kept)
        .append_pair("startIndex", &start.to_string());
    next
}

/// The body at `url` in an unnamed file, asking again while the server is busy.
async fn download(
    client: &reqwest::Client,
    feeds: &Feeds,
    dir: &Path,
    url: &Url,
) -> anyhow::Result<std::fs::File> {
    let mut attempt = 1;
    loop {
        let mut request = client.get(url.clone());
        if url.scheme() == "https"
            && url.host_str() == Some("services.nvd.nist.gov")
            && let Some(key) = &feeds.nvd_api_key
        {
            request = request.header("apiKey", key);
        }
        let response = request.send().await?;
        let status = response.status();
        let busy = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
        if !busy || attempt == ATTEMPTS {
            return store_body(dir, response.error_for_status()?).await;
        }
        tracing::debug!(%url, %status, attempt, "vulnerability feed is busy");
        tokio::time::sleep(feeds.pause * 2u32.pow(attempt)).await;
        attempt += 1;
    }
}

/// Unnamed, and in `dir` rather than a temporary directory that memory may back.
async fn store_body(dir: &Path, response: reqwest::Response) -> anyhow::Result<std::fs::File> {
    use tokio::io::AsyncWriteExt as _;

    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(dir)?);
    let mut size = 0u64;
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        ensure!(size <= MAX_ZIP_BYTES, "larger than {MAX_ZIP_BYTES} bytes");
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(file.into_std().await)
}

/// Reads a downloaded JSON document or zip of them.
async fn parse(file: std::fs::File) -> anyhow::Result<Document> {
    tokio::task::spawn_blocking(move || parse_file(file)).await?
}

fn parse_file(mut file: std::fs::File) -> anyhow::Result<Document> {
    file.rewind()?;
    let mut magic = Vec::new();
    (&mut file).take(4).read_to_end(&mut magic)?;
    file.rewind()?;
    if magic == b"PK\x03\x04" {
        return parse_zip(file);
    }
    let size = file.metadata()?.len();
    ensure!(
        size <= MAX_JSON_BYTES,
        "a JSON document of {size} bytes, more than {MAX_JSON_BYTES}"
    );
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    vuln_db::parse_document(&bytes)
}

/// Reads the records of an OSV export, one JSON file each.
fn parse_zip(file: std::fs::File) -> anyhow::Result<Document> {
    let mut archive = zip::ZipArchive::new(std::io::BufReader::new(file))?;
    let mut document = Document::default();
    let mut unpacked = 0u64;
    let mut bytes = Vec::new();
    for index in 0..archive.len() {
        let entry = archive.by_index(index)?;
        let name = entry.name()?.into_owned();
        if !entry.is_file() || !name.ends_with(".json") {
            continue;
        }
        bytes.clear();
        // The size that the zip claims may be wrong.
        let read = entry
            .take(MAX_ZIP_ENTRY_BYTES + 1)
            .read_to_end(&mut bytes)? as u64;
        ensure!(
            read <= MAX_ZIP_ENTRY_BYTES,
            "{name} is larger than {MAX_ZIP_ENTRY_BYTES} bytes"
        );
        unpacked += read;
        ensure!(
            unpacked <= MAX_UNPACKED_BYTES,
            "the zip unpacks to more than {MAX_UNPACKED_BYTES} bytes"
        );
        let records = vuln_db::parse_document(&bytes).context(name)?;
        document.records += records.records;
        document.advisories.extend(records.advisories);
    }
    Ok(document)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::json;
    use treat::axum::extract::{Query, State};
    use treat::axum::http::StatusCode as HttpStatus;
    use treat::axum::response::{IntoResponse as _, Response};
    use treat::axum::routing::get;
    use treat::axum::{Json, Router};

    use super::*;
    use crate::server::vuln_db::DbState;

    async fn serve(app: Router) -> Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { treat::axum::serve(listener, app).await.unwrap() });
        url.parse().unwrap()
    }

    fn feeds(urls: &[Url]) -> Feeds {
        Feeds {
            urls: urls.to_vec(),
            nvd_api_key: None,
            pause: Duration::from_millis(1),
        }
    }

    fn cve(number: usize) -> serde_json::Value {
        json!({ "cve": {
            "id": format!("CVE-2024-{number}"), "vulnStatus": "Analyzed", "descriptions": [],
            "configurations": [{ "nodes": [{ "operator": "OR", "negate": false, "cpeMatch": [{
                "vulnerable": true, "criteria": "cpe:2.3:a:haxx:curl:*:*:*:*:*:*:*:*",
                "versionEndExcluding": "8.11.0"
            }] }] }]
        } })
    }

    /// Five CVEs in pages of two; the second page is busy at first, and `cut` ends the third early.
    async fn nvd(
        State((calls, cut)): State<(Arc<AtomicUsize>, bool)>,
        Query(query): Query<HashMap<String, String>>,
    ) -> Response {
        let start: usize = query.get("startIndex").map_or(0, |s| s.parse().unwrap());
        assert_eq!(query.get("noRejected").map(String::as_str), Some(""));
        if start == 2 && calls.fetch_add(1, Ordering::Relaxed) == 0 {
            return HttpStatus::SERVICE_UNAVAILABLE.into_response();
        }
        if start == 4 && cut {
            return Json(json!({ "message": "quota exceeded" })).into_response();
        }
        let page: Vec<_> = (start..5.min(start + 2)).map(cve).collect();
        Json(json!({
            "resultsPerPage": page.len(), "startIndex": start, "totalResults": 5,
            "format": "NVD_CVE", "version": "2.0", "vulnerabilities": page,
        }))
        .into_response()
    }

    async fn count(store: &VulnStore) -> usize {
        match store.get().await {
            DbState::Ready(db) => db.matching("curl", "8.10.1").len(),
            state => panic!("{state:?}"),
        }
    }

    #[tokio::test]
    async fn reads_every_nvd_page_and_keeps_the_database_when_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        let store = VulnStore::new(dir.path());
        let server = async |cut| {
            let app = Router::new()
                .route("/cves", get(nvd))
                .with_state((Arc::new(AtomicUsize::new(0)), cut));
            serve(app).await.join("/cves?noRejected").unwrap()
        };
        let good = server(false).await;
        assert_eq!(
            refresh(&store, &feeds(std::slice::from_ref(&good)))
                .await
                .unwrap(),
            5
        );
        assert_eq!(count(&store).await, 5);

        let cut = server(true).await;
        assert!(refresh(&store, &feeds(&[cut])).await.is_err());
        let empty = serve(Router::new().route(
            "/",
            get(async || {
                Json(json!({
                    "resultsPerPage": 0, "startIndex": 0, "totalResults": 0, "vulnerabilities": []
                }))
            }),
        ))
        .await;
        let error =
            serve(Router::new().route("/", get(async || Json(json!({ "error": "x" }))))).await;
        for bad in [empty, error] {
            // One bad feed fails the refresh, also beside a good one.
            assert!(refresh(&store, &feeds(&[good.clone(), bad])).await.is_err());
        }
        assert_eq!(count(&store).await, 5);
    }

    #[tokio::test]
    async fn reads_an_osv_export() {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (id, fixed) in [("PYSEC-2024-1", "2.0"), ("GHSA-a", "3.0")] {
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file(format!("{id}.json"), options).unwrap();
            let record = json!({
                "id": id, "modified": "2024-01-01T00:00:00Z",
                "affected": [{
                    "package": { "ecosystem": "PyPI", "name": "Zope.Interface" },
                    "ranges": [{ "type": "ECOSYSTEM", "events": [
                        { "introduced": "0" }, { "fixed": fixed }
                    ] }]
                }]
            });
            zip.write_all(record.to_string().as_bytes()).unwrap();
        }
        let bytes = zip.finish().unwrap().into_inner();
        let url = serve(Router::new().route("/all.zip", get(async move || bytes.clone()))).await;

        let dir = tempfile::tempdir().unwrap();
        let store = VulnStore::new(dir.path());
        refresh(&store, &feeds(&[url.join("/all.zip").unwrap()]))
            .await
            .unwrap();
        let DbState::Ready(db) = store.get().await else {
            panic!("no database");
        };
        let ids = |version| -> Vec<&str> {
            let found = db.matching("python3.12-zope-interface", version);
            found.iter().map(|advisory| advisory.id.as_str()).collect()
        };
        assert_eq!(ids("1.9"), ["PYSEC-2024-1", "GHSA-a"]);
        assert_eq!(ids("2.1"), ["GHSA-a"]);
    }
}
