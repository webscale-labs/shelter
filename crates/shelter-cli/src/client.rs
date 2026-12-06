//! HTTP client for the Shelter API.

use std::time::Duration;

use anyhow::Context as _;
use anyhow::bail;
use bytes::Bytes;
use prost::Message;
use reqwest::Method;
use reqwest::RequestBuilder;
use reqwest::StatusCode;
use reqwest::Url;
use reqwest::header;
use serde::Serialize;
use serde::de::DeserializeOwned;
use shelter_proto::PROTOCOL_VERSION;
use shelter_proto::http::API_PREFIX;
use shelter_proto::http::CAPABILITY_PROPOSALS;
use shelter_proto::http::CONTENT_TYPE_PACK;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::http::ERROR_CODE_HEADER;
use shelter_proto::http::MAX_HAS_IDS;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::project_api_url;
use shelter_proto::pb;

use crate::credentials;
use crate::credentials::Credential;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest time a request may go without receiving any data.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Prefix of the JSON REST API, relative to the server root.
const REST_PREFIX: &str = "/api/v1";
/// Most redirects one request follows.
const MAX_REDIRECTS: usize = 10;

/// An error response from the server.
#[derive(Debug, thiserror::Error)]
#[error("{message} (server error `{code}`, HTTP {status})")]
pub struct ServerError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
}

/// A connection to a Shelter server, optionally bound to one project.
pub struct Client {
    http: reqwest::Client,
    server: String,
    project_path: String,
    credential: Option<Credential>,
}

/// The HTTP client of the CLI. It follows no redirect itself: [`Client`]
/// follows them, so it decides where the credentials go.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("shelter-cli/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?)
}

/// Whether a request to `url` may carry the credentials of the server
/// rooted at `server`: `url` is the root or below it (same scheme, host,
/// port, and path prefix on a `/` boundary).
fn covers(server: &str, url: &Url) -> bool {
    url.as_str()
        .strip_prefix(server.trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '?']))
}

/// The target of a redirect response, resolved against the request URL, or
/// `None` for any other response.
fn redirect_target(response: &reqwest::Response) -> anyhow::Result<Option<Url>> {
    if !matches!(
        response.status(),
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return Ok(None);
    }
    let Some(location) = response.headers().get(header::LOCATION) else {
        return Ok(None);
    };
    let location = location
        .to_str()
        .with_context(|| format!("invalid redirect location from {}", response.url()))?;
    let target = response
        .url()
        .join(location)
        .with_context(|| format!("invalid redirect location {location:?}"))?;
    if !matches!(target.scheme(), "http" | "https") {
        bail!("{} redirected to an unsupported URL {target}", response.url());
    }
    Ok(Some(target))
}

/// Turns `request` into the request that follows a `status` redirect to
/// `target`: a `303` (and a `301`/`302` of a POST) becomes a GET without a
/// body, as HTTP clients do. The credentials of the server rooted at
/// `server` go only to URLs under that root, never to another origin.
fn redirect_request(request: &mut reqwest::Request, status: StatusCode, target: Url, server: &str) {
    let to_get = status == StatusCode::SEE_OTHER
        || (matches!(status, StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND)
            && *request.method() == Method::POST);
    if to_get {
        *request.method_mut() = Method::GET;
        *request.body_mut() = None;
        request.headers_mut().remove(header::CONTENT_TYPE);
        request.headers_mut().remove(header::CONTENT_LENGTH);
    }
    if !covers(server, &target) {
        request.headers_mut().remove(header::AUTHORIZATION);
        request.headers_mut().remove(header::COOKIE);
    }
    *request.url_mut() = target;
}

/// Turns a non-success response into a [`ServerError`].
async fn check(response: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let header_code = response
        .headers()
        .get(ERROR_CODE_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.as_bytes().to_owned())
        .unwrap_or_default();
    let is_protobuf = content_type == CONTENT_TYPE_PROTOBUF.as_bytes();
    let is_json = content_type.starts_with(b"application/json");
    let body = response.bytes().await.unwrap_or_default();
    let decoded = if is_protobuf {
        pb::Error::decode(body.clone())
            .ok()
            .map(|error| (error.code, error.message))
    } else if is_json {
        serde_json::from_slice::<RestError>(&body)
            .ok()
            .map(|error| (error.code, error.message))
    } else {
        None
    };
    let (code, message) = match decoded {
        Some(decoded) => decoded,
        None => {
            let text = String::from_utf8_lossy(&body);
            let text = text.trim();
            let message = if text.is_empty() || text.len() > 300 {
                status
                    .canonical_reason()
                    .unwrap_or("unexpected response")
                    .to_owned()
            } else {
                text.to_owned()
            };
            (String::new(), message)
        }
    };
    let code = Some(code)
        .filter(|code| !code.is_empty())
        .or(header_code)
        .unwrap_or_else(|| "unknown".to_owned());
    Err(ServerError {
        status,
        code: strip_controls(&code),
        message: strip_controls(&message),
    }
    .into())
}

/// `text` from the server without control characters (C0, DEL and C1)
/// other than newline and tab, so that printing it can't inject terminal
/// escape sequences.
pub fn strip_controls(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}

/// The body of a REST error.
#[derive(serde::Deserialize)]
struct RestError {
    code: String,
    message: String,
}

/// Returns whether `err` is a [`ServerError`] with the given code.
pub fn is_server_error(err: &anyhow::Error, code: &str) -> bool {
    err.downcast_ref::<ServerError>()
        .is_some_and(|server| server.code == code)
}

fn origin(url: &Url) -> anyhow::Result<String> {
    match url.scheme() {
        "http" | "https" => {}
        scheme => bail!("unsupported URL scheme `{scheme}` in {url} (use http or https)"),
    }
    if !url.username().is_empty() || url.password().is_some() {
        bail!(
            "URLs must not contain credentials; store them with `shl auth login {}` instead",
            url.origin().ascii_serialization()
        );
    }
    if url.query().is_some() || url.fragment().is_some() {
        bail!("URL {url} must not have a query or fragment");
    }
    Ok(url.origin().ascii_serialization())
}

fn parse_url(url: &str) -> anyhow::Result<(String, Vec<String>)> {
    let parsed = Url::parse(url).with_context(|| format!("invalid URL {url:?}"))?;
    let origin = origin(&parsed)?;
    let mut segments: Vec<String> = parsed
        .path_segments()
        .map(|segments| segments.map(str::to_owned).collect())
        .unwrap_or_default();
    if segments.last().is_some_and(String::is_empty) {
        segments.pop();
    }
    if segments.iter().any(String::is_empty) {
        bail!("URL {url} has an empty path segment");
    }
    Ok((origin, segments))
}

fn server_root(origin: &str, segments: &[String]) -> String {
    let mut root = origin.to_owned();
    for segment in segments {
        root.push('/');
        root.push_str(segment);
    }
    root
}

/// Validates a server root URL (http(s), no credentials, query, fragment or
/// empty path segment) and returns it without a trailing slash.
pub fn normalize_server_url(url: &str) -> anyhow::Result<String> {
    let (origin, segments) = parse_url(url)?;
    Ok(server_root(&origin, &segments))
}

/// Splits a project URL into its server root and project path: the project
/// path is the last two path segments, the server root everything before.
pub fn split_project_url(url: &str) -> anyhow::Result<(String, String)> {
    let (origin, segments) = parse_url(url)?;
    let Some(k) = segments.len().checked_sub(2) else {
        bail!("{url} is not a project URL (expected `<server>/<owner>/<name>`)");
    };
    let path = segments[k..].join("/");
    if !is_valid_project_path(&path) {
        bail!("{url} is not a project URL: {path:?} is not a valid project path");
    }
    Ok((server_root(&origin, &segments[..k]), path))
}

/// Server root candidates for a URL that names a server or any project on
/// it, shortest first.
pub fn server_candidates(url: &str) -> anyhow::Result<Vec<String>> {
    let (origin, segments) = parse_url(url)?;
    Ok((0..=segments.len())
        .map(|k| server_root(&origin, &segments[..k]))
        .collect())
}

/// Probes a server root.
enum Probe {
    Found(pb::ServerInfo),
    /// A Shelter server that doesn't speak this protocol version.
    Unsupported(Vec<u32>),
    Absent,
}

/// The body of a fetch response, read incrementally.
pub struct FetchBody {
    response: reqwest::Response,
}

impl FetchBody {
    /// Returns the next chunk of the body, or `None` at its end.
    pub async fn chunk(&mut self) -> anyhow::Result<Option<Bytes>> {
        self.response
            .chunk()
            .await
            .context("failed to read the fetch response")
    }
}

impl Client {
    fn with_parts(server: &str, project_path: &str) -> anyhow::Result<Self> {
        let server = server.trim_end_matches('/').to_owned();
        let credential = credentials::lookup(&format!("{server}{API_PREFIX}"))?;
        Ok(Self {
            http: http_client()?,
            server,
            project_path: project_path.to_owned(),
            credential,
        })
    }

    /// A client for project `project_path` on the server rooted at `server`.
    pub fn new(server: &str, project_path: &str) -> anyhow::Result<Self> {
        if !is_valid_project_path(project_path) {
            bail!("invalid project path {project_path:?}");
        }
        Self::with_parts(server, project_path)
    }

    /// A client for server-wide endpoints (info, project list).
    pub fn for_server(server: &str) -> anyhow::Result<Self> {
        Self::with_parts(server, "")
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn project_path(&self) -> &str {
        &self.project_path
    }

    /// The user-facing project URL.
    pub fn url(&self) -> String {
        format!("{}/{}", self.server, self.project_path)
    }

    /// Finds the server root and project path of a project URL and checks
    /// that `{root}/api/shelter/v1/info` is a Shelter server.
    pub async fn discover(url: &str) -> anyhow::Result<(Self, pb::ServerInfo)> {
        let (server, path) = split_project_url(url)?;
        let client = Self::new(&server, &path)?;
        match client.probe().await? {
            Probe::Found(info) => Ok((client, info)),
            Probe::Unsupported(versions) => Err(not_found_error(url, Some((server, versions)))),
            Probe::Absent => Err(not_found_error(url, None)),
        }
    }

    /// Like [`Client::discover`] for a URL naming a server root or any
    /// project on it; the returned client has no project.
    pub async fn discover_server(url: &str) -> anyhow::Result<(Self, pb::ServerInfo)> {
        let mut unsupported = None;
        for server in server_candidates(url)? {
            let client = Self::for_server(&server)?;
            match client.probe().await? {
                Probe::Found(info) => return Ok((client, info)),
                Probe::Unsupported(versions) => unsupported = Some((server, versions)),
                Probe::Absent => {}
            }
        }
        Err(not_found_error(url, unsupported))
    }

    async fn probe(&self) -> anyhow::Result<Probe> {
        let url = format!("{}{API_PREFIX}/info", self.server);
        let response = self.execute(self.request(Method::GET, &url), &url).await?;
        let is_protobuf = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes() == CONTENT_TYPE_PROTOBUF.as_bytes());
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(self.auth_hint(check(response).await.unwrap_err()));
        }
        if !response.status().is_success() || !is_protobuf {
            return Ok(Probe::Absent);
        }
        let Ok(info) = pb::ServerInfo::decode(response.bytes().await?) else {
            return Ok(Probe::Absent);
        };
        if info.api_versions.is_empty() {
            Ok(Probe::Absent)
        } else if info.api_versions.contains(&PROTOCOL_VERSION) {
            Ok(Probe::Found(info))
        } else {
            Ok(Probe::Unsupported(info.api_versions))
        }
    }

    fn request(&self, method: Method, url: &str) -> RequestBuilder {
        let request = self.http.request(method, url);
        match &self.credential {
            None => request,
            Some(Credential::Bearer(token)) => request.bearer_auth(token),
            Some(Credential::Basic { username, password }) => {
                request.basic_auth(username, Some(password))
            }
        }
    }

    fn auth_hint(&self, err: anyhow::Error) -> anyhow::Error {
        match err.downcast_ref::<ServerError>() {
            Some(server) if server.status == StatusCode::UNAUTHORIZED => {
                let hint = if self.credential.is_some() {
                    "the stored credentials (or $SHELTER_TOKEN) were rejected; sign in again with"
                } else {
                    "sign in with"
                };
                err.context(format!(
                    "{} requires authentication; {hint} `shl auth login {}`",
                    self.server, self.server
                ))
            }
            _ => err,
        }
    }

    /// Sends `request`, following redirects (see [`redirect_request`]).
    async fn execute(
        &self,
        request: RequestBuilder,
        url: &str,
    ) -> anyhow::Result<reqwest::Response> {
        let mut request = request
            .build()
            .with_context(|| format!("invalid request to {url}"))?;
        for _ in 0..=MAX_REDIRECTS {
            let again = request.try_clone();
            let response = self
                .http
                .execute(request)
                .await
                .with_context(|| format!("failed to reach {url}"))?;
            let Some(target) = redirect_target(&response)? else {
                return Ok(response);
            };
            let mut next = again
                .with_context(|| format!("cannot repeat the request to {url} at {target}"))?;
            redirect_request(&mut next, response.status(), target, &self.server);
            request = next;
        }
        bail!("too many redirects from {url}")
    }

    async fn send(&self, request: RequestBuilder, url: &str) -> anyhow::Result<reqwest::Response> {
        let response = self.execute(request, url).await?;
        check(response).await.map_err(|err| self.auth_hint(err))
    }

    async fn get<T: Message + Default>(&self, url: &str) -> anyhow::Result<T> {
        let response = self.send(self.request(Method::GET, url), url).await?;
        decode(response, url).await
    }

    async fn post<Req: Message, Resp: Message + Default>(
        &self,
        url: &str,
        request: &Req,
    ) -> anyhow::Result<Resp> {
        let response = self
            .post_raw(url, CONTENT_TYPE_PROTOBUF, request.encode_to_vec())
            .await?;
        decode(response, url).await
    }

    async fn post_raw(
        &self,
        url: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> anyhow::Result<reqwest::Response> {
        let request = self
            .request(Method::POST, url)
            .header(header::CONTENT_TYPE, content_type)
            .body(body);
        self.send(request, url).await
    }

    fn project_url(&self, endpoint: &str) -> String {
        project_api_url(&self.server, &self.project_path, endpoint)
    }

    fn api_url(&self, suffix: &str, query: &[(&str, String)]) -> anyhow::Result<String> {
        let mut url = Url::parse(&format!("{}{API_PREFIX}{suffix}", self.server))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url.into())
    }

    fn project_url_with_query(
        &self,
        endpoint: &str,
        query: &[(&str, String)],
    ) -> anyhow::Result<String> {
        let mut url = Url::parse(&self.project_url(endpoint))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url.into())
    }

    pub async fn server_info(&self) -> anyhow::Result<pb::ServerInfo> {
        self.get(&self.api_url("/info", &[])?).await
    }

    /// Whether the server hosts proposals (advertises
    /// [`CAPABILITY_PROPOSALS`]).
    pub async fn supports_proposals(&self) -> anyhow::Result<bool> {
        let info = self.server_info().await?;
        Ok(info
            .capabilities
            .iter()
            .any(|capability| capability == CAPABILITY_PROPOSALS))
    }

    /// Returns `None` if the project does not exist.
    pub async fn project_info(&self) -> anyhow::Result<Option<pb::ProjectInfo>> {
        match self.get(&self.project_url("")).await {
            Ok(info) => Ok(Some(info)),
            Err(err) if is_server_error(&err, "project_not_found") => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub async fn create_project(
        &self,
        request: &pb::CreateProjectRequest,
    ) -> anyhow::Result<pb::ProjectInfo> {
        self.post(&self.project_url(""), request).await
    }

    /// Updates the project; returns its updated info.
    pub async fn update_project(
        &self,
        request: &pb::UpdateProjectRequest,
    ) -> anyhow::Result<pb::ProjectInfo> {
        let url = self.project_url("");
        let request = self
            .request(Method::PATCH, &url)
            .header(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF)
            .body(request.encode_to_vec());
        let response = self.send(request, &url).await?;
        decode(response, &url).await
    }

    /// Deletes the project. A non-empty `project_id` guards the request: it
    /// fails with `project_id_mismatch` if the project has another ID.
    pub async fn delete_project(&self, project_id: &[u8]) -> anyhow::Result<()> {
        let mut query = Vec::new();
        if !project_id.is_empty() {
            query.push(("project_id", hex::encode(project_id)));
        }
        let url = self.project_url_with_query("", &query)?;
        self.send(self.request(Method::DELETE, &url), &url).await?;
        Ok(())
    }

    /// Lists projects whose path starts with `prefix`, after `after`.
    /// `limit == 0` uses the server's default page size.
    pub async fn list_projects(
        &self,
        prefix: &str,
        after: &str,
        limit: u32,
    ) -> anyhow::Result<pb::ProjectList> {
        let mut query = Vec::new();
        if !prefix.is_empty() {
            query.push(("prefix", prefix.to_owned()));
        }
        if !after.is_empty() {
            query.push(("after", after.to_owned()));
        }
        if limit > 0 {
            query.push(("limit", limit.to_string()));
        }
        self.get(&self.api_url("/projects", &query)?).await
    }

    pub async fn view(&self) -> anyhow::Result<pb::View> {
        self.get(&self.project_url("view")).await
    }

    /// Lists up to `limit` operations, newest first, starting below
    /// sequence number `before`.
    pub async fn ops(&self, limit: u64, before: Option<u64>) -> anyhow::Result<pb::OperationLog> {
        let mut query = vec![("limit", limit.to_string())];
        if let Some(before) = before {
            query.push(("before", before.to_string()));
        }
        self.get(&self.project_url_with_query("ops", &query)?).await
    }

    /// Asks which of `ids` the server has.
    pub async fn has(&self, ids: &[Bytes]) -> anyhow::Result<Vec<bool>> {
        let url = self.project_url("has");
        let mut result = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(MAX_HAS_IDS) {
            let request = pb::HasRequest {
                commit_ids: chunk.to_vec(),
            };
            let response: pb::HasResponse = self.post(&url, &request).await?;
            if response.bitmap.len() != chunk.len().div_ceil(8) {
                bail!("malformed `has` response from {url}");
            }
            result.extend((0..chunk.len()).map(|i| response.bitmap[i / 8] & (1 << (i % 8)) != 0));
        }
        Ok(result)
    }

    /// Uploads a pack. `bases` name earlier uploads whose objects may serve
    /// as delta bases for this one.
    pub async fn upload_pack(
        &self,
        pack: Vec<u8>,
        bases: &[String],
    ) -> anyhow::Result<pb::PackUploadResponse> {
        let query: Vec<_> = bases.iter().map(|id| ("base", id.clone())).collect();
        let url = self.project_url_with_query("packs", &query)?;
        let response = self.post_raw(&url, CONTENT_TYPE_PACK, pack).await?;
        decode(response, &url).await
    }

    /// Returns the evaluated push, accepted or not.
    pub async fn push(&self, request: &pb::PushRequest) -> anyhow::Result<pb::PushResponse> {
        self.post(&self.project_url("push"), request).await
    }

    /// Starts a fetch and returns its body.
    ///
    /// Full clones may be answered with a `303` redirect to a cached,
    /// immutable snapshot, which is followed with a GET (credentials only
    /// under the server root). If the snapshot was superseded in between
    /// (`clone_expired`), the fetch is retried once.
    pub async fn fetch(&self, request: &pb::FetchRequest) -> anyhow::Result<FetchBody> {
        let url = self.project_url("fetch");
        let body = request.encode_to_vec();
        let response = match self
            .post_raw(&url, CONTENT_TYPE_PROTOBUF, body.clone())
            .await
        {
            Err(err) if is_server_error(&err, "clone_expired") => {
                self.post_raw(&url, CONTENT_TYPE_PROTOBUF, body).await?
            }
            result => result?,
        };
        Ok(FetchBody { response })
    }

    /// The URL of a REST resource of the project:
    /// `{server}/api/v1/projects/{owner}/{name}/{resource}`.
    fn rest_url(&self, resource: &str, query: &[(&str, String)]) -> anyhow::Result<String> {
        let mut url = Url::parse(&format!(
            "{}{REST_PREFIX}/projects/{}/{resource}",
            self.server, self.project_path
        ))?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url.into())
    }

    async fn rest<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        body: Option<&impl Serialize>,
    ) -> anyhow::Result<T> {
        let mut request = self
            .request(method, url)
            .header(header::ACCEPT, "application/json");
        if let Some(body) = body {
            request = request
                .header(header::CONTENT_TYPE, "application/json")
                .body(serde_json::to_vec(body)?);
        }
        let response = self.send(request, url).await?;
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("failed to read the response from {url}"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("malformed response from {url}"))
    }

    /// One page of the project's proposals, most recently updated first.
    pub async fn proposals(&self, query: &ProposalQuery) -> anyhow::Result<ProposalPage> {
        let mut pairs = vec![("offset", query.offset.to_string())];
        if let Some(state) = &query.state {
            pairs.push(("state", state.clone()));
        }
        if let Some(author) = &query.author {
            pairs.push(("author", author.clone()));
        }
        if let Some(source_ref) = &query.source_ref {
            pairs.push(("source_ref", source_ref.clone()));
        }
        let url = self.rest_url("proposals", &pairs)?;
        self.rest(Method::GET, &url, None::<&()>).await
    }

    pub async fn proposal(&self, number: u64) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url(&format!("proposals/{number}"), &[])?;
        self.rest(Method::GET, &url, None::<&()>).await
    }

    pub async fn create_proposal(
        &self,
        request: &CreateProposal,
    ) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url("proposals", &[])?;
        self.rest(Method::POST, &url, Some(request)).await
    }

    /// Edits the title, body, or state of proposal `#number`.
    pub async fn patch_proposal(
        &self,
        number: u64,
        patch: &ProposalPatch,
    ) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url(&format!("proposals/{number}"), &[])?;
        self.rest(Method::PATCH, &url, Some(patch)).await
    }

    /// Adds a cut point at `change_id` (reverse hex) to proposal `#number`.
    pub async fn set_proposal_cut(
        &self,
        number: u64,
        change_id: &str,
    ) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url(&format!("proposals/{number}/cuts/{change_id}"), &[])?;
        self.rest(Method::PUT, &url, Some(&serde_json::json!({})))
            .await
    }

    /// Checks the credential for the server: `GET …/info`, which needs an
    /// authenticated caller. `Ok(false)` when the server answers `401`.
    pub async fn check_auth(&self) -> anyhow::Result<bool> {
        let url = self.api_url("/info", &[])?;
        let response = self.execute(self.request(Method::GET, &url), &url).await?;
        if response.status() == StatusCode::UNAUTHORIZED {
            return Ok(false);
        }
        check(response).await?;
        Ok(true)
    }

    /// Whether this client sends a credential.
    pub fn has_credential(&self) -> bool {
        self.credential.is_some()
    }

    /// The URL of a REST resource of the caller:
    /// `{server}/api/v1/user/{segments…}`.
    fn user_url(&self, segments: &[&str]) -> anyhow::Result<String> {
        let mut url = Url::parse(&format!("{}{REST_PREFIX}/user", self.server))?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("invalid server URL {}", self.server))?
            .extend(segments);
        Ok(url.into())
    }

    /// The caller's SSH signing keys.
    pub async fn signing_keys(&self) -> anyhow::Result<Vec<SigningKey>> {
        let url = self.user_url(&["signing-keys"])?;
        self.rest(Method::GET, &url, None::<&()>).await
    }

    /// Registers an OpenSSH public key (`ssh-ed25519 AAAA… comment`) as a
    /// signing key of the caller.
    pub async fn add_signing_key(&self, title: &str, public_key: &str) -> anyhow::Result<SigningKey> {
        let url = self.user_url(&["signing-keys"])?;
        let body = serde_json::json!({ "title": title, "public_key": public_key });
        self.rest(Method::POST, &url, Some(&body)).await
    }

    /// Removes the caller's signing key `id`.
    pub async fn remove_signing_key(&self, id: &str) -> anyhow::Result<()> {
        let url = self.user_url(&["signing-keys", id])?;
        let request = self
            .request(Method::DELETE, &url)
            .header(header::ACCEPT, "application/json");
        self.send(request, &url).await?;
        Ok(())
    }
}

/// A signing key of the caller (`GET /api/v1/user/signing-keys`).
#[derive(Clone, Debug, serde::Deserialize)]
pub struct SigningKey {
    #[serde(deserialize_with = "clean")]
    pub id: String,
    #[serde(deserialize_with = "clean")]
    pub title: String,
    /// E.g. `ssh-ed25519`.
    #[serde(deserialize_with = "clean")]
    pub key_type: String,
    /// `SHA256:…`.
    #[serde(deserialize_with = "clean")]
    pub fingerprint: String,
    /// RFC 3339.
    #[serde(deserialize_with = "clean")]
    pub created_at: String,
}

async fn decode<T: Message + Default>(response: reqwest::Response, url: &str) -> anyhow::Result<T> {
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("failed to read the response from {url}"))?;
    T::decode(bytes).with_context(|| format!("malformed response from {url}"))
}

/// The query of a proposal list (`GET …/proposals`).
#[derive(Clone, Debug, Default)]
pub struct ProposalQuery {
    /// `open`, `draft`, `merged`, or `closed`.
    pub state: Option<String>,
    /// A username, or `@me` for the caller.
    pub author: Option<String>,
    pub source_ref: Option<String>,
    pub offset: u64,
}

/// The body of `POST …/proposals`.
#[derive(Clone, Debug, Serialize)]
pub struct CreateProposal {
    pub title: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_bookmark: Option<String>,
    pub draft: bool,
    /// Change IDs (reverse hex) of the cut points.
    pub cuts: Vec<String>,
    pub source: ProposalSource,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalSource {
    Bookmark(String),
    Anonymous {
        head_commit_id: String,
        packs: Vec<String>,
    },
}

/// The body of `PATCH …/proposals/{n}`; absent fields stay unchanged.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ProposalPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
}

impl ProposalPatch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.body.is_none() && self.state.is_none()
    }
}

/// Deserializes a server-supplied string through [`strip_controls`].
fn clean<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let text = <String as serde::Deserialize>::deserialize(deserializer)?;
    Ok(strip_controls(&text))
}

/// [`clean`] for an optional string.
fn clean_option<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    let text = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(text.map(|text| strip_controls(&text)))
}

/// [`clean`] for a list of strings.
fn clean_vec<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let texts = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
    Ok(texts.iter().map(|text| strip_controls(text)).collect())
}

/// The fields of a proposal list entry (and a detail's head) the CLI uses.
/// Every string the CLI may print is stripped of control characters.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProposalSummary {
    pub number: u64,
    #[serde(deserialize_with = "clean")]
    pub title: String,
    #[serde(deserialize_with = "clean")]
    pub state: String,
    /// `bookmark` or `anonymous`.
    #[serde(deserialize_with = "clean")]
    pub source_kind: String,
    #[serde(deserialize_with = "clean")]
    pub source_ref: String,
    #[serde(deserialize_with = "clean")]
    pub to_bookmark: String,
    #[serde(deserialize_with = "clean")]
    pub author: String,
    pub head_commit_id: Option<String>,
    pub revision: Option<i64>,
    pub group_count: i64,
    pub merged_groups: i64,
    pub next_group_mergeable: bool,
    #[serde(default, deserialize_with = "clean_option")]
    pub gate_error: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProposalPage {
    pub proposals: Vec<ProposalSummary>,
    pub more: bool,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProposalDetail {
    pub proposal: ProposalSummary,
    #[serde(deserialize_with = "clean")]
    pub body: String,
    pub commits: Vec<ProposalCommit>,
    pub groups: Vec<ProposalGroup>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProposalCommit {
    #[serde(deserialize_with = "clean")]
    pub commit_id: String,
    /// Reverse hex.
    #[serde(deserialize_with = "clean")]
    pub change_id: String,
    /// The first line of the description.
    #[serde(deserialize_with = "clean")]
    pub description: String,
    pub conflicted: bool,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ProposalGroup {
    #[serde(default, deserialize_with = "clean_option")]
    pub title: Option<String>,
    /// `open`, `draft`, or `merged`.
    #[serde(deserialize_with = "clean")]
    pub state: String,
    pub change_ids: Vec<String>,
    pub tip_commit_id: Option<String>,
    #[serde(deserialize_with = "clean_vec")]
    pub approved_by: Vec<String>,
    pub merged_head_commit_id: Option<String>,
}

fn not_found_error(url: &str, unsupported: Option<(String, Vec<u32>)>) -> anyhow::Error {
    match unsupported {
        Some((server, versions)) => anyhow::anyhow!(
            "the Shelter server at {server} supports API versions {versions:?}, but this client \
             requires version {PROTOCOL_VERSION}"
        ),
        None => anyhow::anyhow!("no Shelter server found at {url}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_project_urls() {
        assert_eq!(
            split_project_url("https://host/alice/project").unwrap(),
            ("https://host".to_owned(), "alice/project".to_owned())
        );
        assert_eq!(
            split_project_url("https://host:8443/prefix/alice/project/").unwrap(),
            (
                "https://host:8443/prefix".to_owned(),
                "alice/project".to_owned()
            )
        );
    }

    #[test]
    fn rejects_unusable_urls() {
        assert!(split_project_url("https://host/alice").is_err());
        assert!(split_project_url("https://host").is_err());
        assert!(split_project_url("https://host/.well-known/project").is_err());
        assert!(split_project_url("https://user:pw@host/alice/project").is_err());
        assert!(split_project_url("https://user@host/alice/project").is_err());
        assert!(split_project_url("https://host/alice/project?x=1").is_err());
        assert!(split_project_url("https://host/alice/project#top").is_err());
        assert!(split_project_url("https://host/alice//project").is_err());
        assert!(split_project_url("ssh://host/alice/project").is_err());
        assert!(split_project_url("alice/project").is_err());
    }

    #[test]
    fn server_candidates_include_every_prefix() {
        assert_eq!(
            server_candidates("https://host/prefix/alice/project").unwrap(),
            [
                "https://host",
                "https://host/prefix",
                "https://host/prefix/alice",
                "https://host/prefix/alice/project",
            ]
        );
        assert_eq!(
            server_candidates("https://host/").unwrap(),
            ["https://host"]
        );
    }

    #[test]
    fn strips_control_characters() {
        assert_eq!(
            strip_controls("a\u{1b}[31mb\u{7}\u{7f}\u{9b}c\n\td\r"),
            "a[31mbc\n\td"
        );
        let summary: ProposalSummary = serde_json::from_value(serde_json::json!({
            "number": 1, "title": "x\u{1b}]52;c;y\u{7}", "state": "open",
            "source_kind": "anonymous", "source_ref": "pr-1", "to_bookmark": "main",
            "author": "a\u{85}b", "head_commit_id": null, "revision": null,
            "group_count": 0, "merged_groups": 0, "next_group_mergeable": false,
        }))
        .unwrap();
        assert_eq!(summary.title, "x]52;c;y");
        assert_eq!(summary.author, "ab");
        assert_eq!(summary.revision, None);
        assert_eq!(summary.gate_error, None);
    }

    #[test]
    fn normalizes_server_urls() {
        assert_eq!(
            normalize_server_url("https://host/prefix/").unwrap(),
            "https://host/prefix"
        );
        assert_eq!(
            normalize_server_url("http://host:8080").unwrap(),
            "http://host:8080"
        );
        assert!(normalize_server_url("https://user@host").is_err());
        assert!(normalize_server_url("https://host/?x=1").is_err());
        assert!(normalize_server_url("https://host/#top").is_err());
        assert!(normalize_server_url("ssh://host").is_err());
        assert!(normalize_server_url("host").is_err());
    }

    #[test]
    fn credentials_stay_under_the_server_root() {
        let url = |url: &str| Url::parse(url).unwrap();
        assert!(covers("https://host", &url("https://host/api/shelter/v1/info")));
        assert!(covers("https://host/shelter", &url("https://host/shelter/x?y=1")));
        assert!(covers("https://host/shelter", &url("https://host/shelter")));
        assert!(!covers("https://host/shelter", &url("https://host/shelterx/y")));
        assert!(!covers("https://host/shelter", &url("https://host/other")));
        assert!(!covers("https://host", &url("https://host.evil/x")));
        assert!(!covers("https://host", &url("https://host:8443/x")));
        assert!(!covers("https://host", &url("http://host/x")));
        assert!(!covers("https://host", &url("https://host@evil/x")));
    }

    fn authorized_post(url: &str) -> reqwest::Request {
        let mut request = reqwest::Request::new(Method::POST, Url::parse(url).unwrap());
        let headers = request.headers_mut();
        headers.insert(header::AUTHORIZATION, "Bearer secret".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF.parse().unwrap());
        *request.body_mut() = Some(b"request".to_vec().into());
        request
    }

    #[test]
    fn clone_redirect_keeps_credentials_on_the_server() {
        let fetch = "https://host/api/shelter/v1/projects/a/b/fetch";
        let mut request = authorized_post(fetch);
        let target = Url::parse(fetch).unwrap().join("clones/abc").unwrap();
        redirect_request(&mut request, StatusCode::SEE_OTHER, target, "https://host");
        assert_eq!(*request.method(), Method::GET);
        assert!(request.body().is_none());
        assert!(request.headers().get(header::CONTENT_TYPE).is_none());
        assert_eq!(
            request.url().as_str(),
            "https://host/api/shelter/v1/projects/a/b/clones/abc"
        );
        assert_eq!(
            request.headers().get(header::AUTHORIZATION).unwrap(),
            "Bearer secret"
        );
    }

    #[test]
    fn redirect_to_another_origin_drops_credentials() {
        let mut request = authorized_post("https://host/api/shelter/v1/projects/a/b/fetch");
        let target = Url::parse("https://cdn.example/clones/abc").unwrap();
        redirect_request(&mut request, StatusCode::SEE_OTHER, target, "https://host");
        assert!(request.headers().get(header::AUTHORIZATION).is_none());
        assert_eq!(request.url().as_str(), "https://cdn.example/clones/abc");

        // A 307 repeats the method and body, still without credentials.
        let mut request = authorized_post("https://host/api/shelter/v1/info");
        let target = Url::parse("http://host/api/shelter/v1/info").unwrap();
        redirect_request(
            &mut request,
            StatusCode::TEMPORARY_REDIRECT,
            target,
            "https://host",
        );
        assert_eq!(*request.method(), Method::POST);
        assert!(request.body().is_some());
        assert!(request.headers().get(header::AUTHORIZATION).is_none());
    }
}
