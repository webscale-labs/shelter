use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Context as _;
use anyhow::bail;
use bytes::Bytes;
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use prost::Message;
use reqwest::Method;
use reqwest::RequestBuilder;
use reqwest::StatusCode;
use reqwest::Url;
use reqwest::header;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use shelter_proto::PROTOCOL_VERSION;
use shelter_proto::http::API_PREFIX;
use shelter_proto::http::CAPABILITY_PROPOSALS;
use shelter_proto::http::CAPABILITY_SCHEDULED_DELETION;
use shelter_proto::http::CONTENT_TYPE_PACK;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::http::ERROR_CODE_HEADER;
use shelter_proto::http::MAX_HAS_IDS;
use shelter_proto::http::error_code;
use shelter_proto::http::is_valid_project_path;
use shelter_proto::http::project_api_url;
use shelter_proto::pb;
use shelter_proto::rest;
use shelter_proto::rest::AddProposalLink;
use shelter_proto::rest::AddSigningKey;
use shelter_proto::rest::AnswerInvite;
use shelter_proto::rest::ChangeCollaborator;
use shelter_proto::rest::Collaborator;
use shelter_proto::rest::Collaborators;
use shelter_proto::rest::CreateProposal;
use shelter_proto::rest::EndedToken;
use shelter_proto::rest::InviteCollaborator;
use shelter_proto::rest::ProjectInvite;
use shelter_proto::rest::ProjectRole;
use shelter_proto::rest::ProposalDetail;
use shelter_proto::rest::ProposalLinks;
use shelter_proto::rest::ProposalPatch;
use shelter_proto::rest::ProposalPinsView;
use shelter_proto::rest::ProposalState;
use shelter_proto::rest::ProposalSummary;
use shelter_proto::rest::RestError;
use shelter_proto::rest::SigningKey;
use shelter_proto::rest::SigningKeyChallenge;
use shelter_proto::rest::one_line;
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;

use crate::credentials;
use crate::credentials::Credential;
use crate::servers;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Longest time a request may go without receiving any data, unless it has a deadline of its own.
/// `$SHELTER_TIMEOUT` sets another number of seconds.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// An upload may go this many times longer without the server taking any of it. The system buffers
/// a few MiB, and the server lets uploads of one user wait for each other.
const UPLOAD_PATIENCE: u32 = 3;
/// How long the server may take to answer an upload once it has all of it. The server gives up after
/// 45 minutes itself (`DECODE_TIME` in its `work.rs`), and says so. While it checks the history, it
/// answers sooner, with [`error_code::PACKS_CHECKING`].
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// An upload is handed to the connection in pieces of this size.
const UPLOAD_PIECE: usize = 64 << 10;
/// How often a request is tried that the server refuses because others of the user are running,
/// and the longest wait in between; the first is a second. The server itself waits up to a minute
/// before it refuses.
const BUSY_ATTEMPTS: u32 = 60;
const BUSY_WAIT: Duration = Duration::from_secs(10);
/// The wait before a request goes to a server again that still checks its packs.
const CHECKING_WAIT: Duration = Duration::from_secs(2);
/// The deadline of a request that boots, saves or restores a VM, or waits for the only CI slot.
const VM_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Projects per page of a list.
const PROJECTS_PER_PAGE: u32 = 100;
/// How much longer than a command the request that runs it may take.
const COMMAND_MARGIN: Duration = Duration::from_secs(60);
/// The longest that the server lets a command run in a debug VM.
const MAX_COMMAND: Duration = Duration::from_secs(600);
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
    /// For requests that the server answers only when it is done ([`Client::slow_request`]).
    patient: OnceLock<reqwest::Client>,
    server: String,
    project_path: String,
    /// Hex ID that the project must have, if the client is for a remote: another project may have
    /// taken the path since.
    project_id: Option<String>,
    credential: Option<Credential>,
}

/// [`READ_TIMEOUT`], or what `$SHELTER_TIMEOUT` says.
fn read_timeout() -> Duration {
    let seconds = std::env::var("SHELTER_TIMEOUT").ok();
    let seconds = seconds.and_then(|seconds| seconds.trim().parse().ok());
    seconds
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|timeout| !timeout.is_zero())
        .unwrap_or(READ_TIMEOUT)
}

/// The HTTP client of the CLI. It follows no redirect itself: [`Client`]
/// follows them, so it decides where the credentials go.
pub fn http_client() -> anyhow::Result<reqwest::Client> {
    Ok(client_builder().read_timeout(read_timeout()).build()?)
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("shelter-cli/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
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
        bail!(
            "{} redirected to an unsupported URL {target}",
            response.url()
        );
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

async fn check(response: reqwest::Response) -> anyhow::Result<reqwest::Response> {
    if response.status().is_success() {
        Ok(response)
    } else {
        Err(server_error(response).await.into())
    }
}

/// The [`ServerError`] of a non-success response.
async fn server_error(response: reqwest::Response) -> ServerError {
    let status = response.status();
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
        pb::Error::decode(&body[..])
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
    ServerError {
        status,
        code: one_line(&code),
        message: one_line(&message),
    }
}

pub fn is_server_error(err: &anyhow::Error, code: &str) -> bool {
    err.downcast_ref::<ServerError>()
        .is_some_and(|server| server.code == code)
}

/// Whether a server refused the credentials, whose code differs between the protocol and REST.
pub fn is_unauthorized(err: &anyhow::Error) -> bool {
    err.downcast_ref::<ServerError>()
        .is_some_and(|server| server.status == StatusCode::UNAUTHORIZED)
}

/// Whether a server refused a push or proposal for an uploaded pack it no
/// longer has (collected, or never uploaded): the packs must be sent again.
pub fn is_lost_pack_error(err: &anyhow::Error) -> bool {
    is_server_error(err, error_code::UNKNOWN_PACK)
        || is_server_error(err, error_code::MISSING_OBJECT)
}

/// Sends a request again while the server has no room for it, up to [`BUSY_ATTEMPTS`] times, and
/// for as long as it still checks the uploaded packs, which it ends itself after some hours. A
/// request with either answer has changed nothing.
async fn while_busy<T>(send: impl AsyncFn() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let mut checking = false;
    let mut attempts = 1;
    loop {
        let err = match send().await {
            Ok(answer) => return Ok(answer),
            Err(err) => err,
        };
        let code = err.downcast_ref::<ServerError>().map(|err| &*err.code);
        let wait = match code {
            Some(error_code::UPLOADS_BUSY | error_code::PROJECTS_BUSY)
                if attempts < BUSY_ATTEMPTS =>
            {
                if attempts == 1 {
                    eprintln!("The server is busy with other requests; waiting.");
                }
                let wait = Duration::from_secs(1 << (attempts - 1).min(4)).min(BUSY_WAIT);
                attempts += 1;
                wait
            }
            Some(error_code::PACKS_CHECKING) => {
                if !checking {
                    eprintln!("The server is checking the uploaded commits; waiting.");
                    checking = true;
                }
                CHECKING_WAIT
            }
            _ => return Err(err),
        };
        tokio::time::sleep(wait).await;
    }
}

/// How far an upload is.
#[derive(Clone, Copy)]
struct UploadProgress {
    /// When the connection last took a piece.
    moved: Instant,
    /// Whether it took all of them.
    done: bool,
}

/// `body` in pieces that move `progress` along.
fn upload_body(body: &Bytes, progress: &Arc<Mutex<UploadProgress>>) -> reqwest::Body {
    let (mut rest, progress) = (body.clone(), progress.clone());
    let pieces = std::iter::from_fn(move || {
        let mut progress = progress.lock();
        progress.moved = Instant::now();
        let piece = rest.split_to(rest.len().min(UPLOAD_PIECE));
        // Over HTTP/1.1, nobody asks again after the last piece.
        progress.done = rest.is_empty();
        (!piece.is_empty()).then_some(piece)
    });
    reqwest::Body::wrap_stream(futures::stream::iter(pieces.map(Ok::<_, std::io::Error>)))
}

/// `url` with the query parameters `query` appended.
fn with_query(url: &str, query: &[(&str, String)]) -> anyhow::Result<String> {
    let mut url = Url::parse(url)?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url.into())
}

/// `url` with `segments` appended to its path, percent-encoded.
fn with_segments<'a>(
    url: &str,
    segments: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<String> {
    let mut url = Url::parse(url)?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("invalid server URL"))?
        .extend(segments);
    Ok(url.into())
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
/// path is the last two path segments, percent-decoded (`+` stays a plus), the
/// server root everything before.
pub fn split_project_url(url: &str) -> anyhow::Result<(String, String)> {
    let (origin, segments) = parse_url(url)?;
    let Some(k) = segments.len().checked_sub(2) else {
        bail!("{url} is not a project URL (expected `<server>/<owner>/<name>`)");
    };
    let path = segments[k..]
        .iter()
        .map(|segment| percent_decode_str(segment).decode_utf8())
        .collect::<Result<Vec<_>, _>>()
        .with_context(|| format!("{url} is not a project URL"))?
        .join("/");
    if !is_valid_project_path(&path) {
        bail!("{url} is not a project URL: {path:?} is not a valid project path");
    }
    Ok((server_root(&origin, &segments[..k]), path))
}

/// Server root candidates for a URL that names a server or any project on
/// it, shortest first.
fn server_candidates(url: &str) -> anyhow::Result<Vec<String>> {
    let (origin, segments) = parse_url(url)?;
    Ok((0..=segments.len())
        .map(|k| server_root(&origin, &segments[..k]))
        .collect())
}

/// What probing a server root found.
enum Probe {
    Found(pb::ServerInfo),
    /// A Shelter server that doesn't speak this protocol version.
    Unsupported(Vec<u32>),
    Absent,
}

/// A fetch response body, read incrementally.
pub struct FetchBody {
    response: reqwest::Response,
}

impl FetchBody {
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
            patient: OnceLock::new(),
            server,
            project_path: project_path.to_owned(),
            project_id: None,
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

    /// A client for the project of `reference` ([`servers::project_url`]). Asks the server nothing.
    pub fn for_reference(reference: &str) -> anyhow::Result<Self> {
        let (server, path) = split_project_url(&servers::project_url(reference)?)?;
        Self::new(&server, &path)
    }

    /// A client for server-wide endpoints (info, project list).
    pub fn for_server(server: &str) -> anyhow::Result<Self> {
        Self::with_parts(server, "")
    }

    /// This client for the project with the hex ID `project_id` only: the server refuses its
    /// protocol requests with `project_id_mismatch` if the path has another project now.
    pub fn for_project_id(mut self, project_id: &str) -> Self {
        self.project_id = Some(project_id.to_owned());
        self
    }

    /// Overrides the client's credential with an explicit bearer token (e.g. `shld_...`).
    pub fn with_bearer_token(mut self, token: String) -> Self {
        self.credential = Some(Credential::Bearer { token });
        self
    }

    /// [`Self::with_bearer_token`] of a `--token`, unless it is missing or blank.
    pub fn with_token_option(self, token: Option<&str>) -> Self {
        match token.map(str::trim).filter(|token| !token.is_empty()) {
            Some(token) => self.with_bearer_token(token.to_owned()),
            None => self,
        }
    }

    /// Returns the configured credential, if any.
    pub fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    pub fn project_path(&self) -> &str {
        &self.project_path
    }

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
        let url = self.api_url("/info", &[])?;
        let response = self.execute(self.request(Method::GET, &url), &url).await?;
        let is_protobuf = response
            .headers()
            .get(header::CONTENT_TYPE)
            .is_some_and(|v| v.as_bytes() == CONTENT_TYPE_PROTOBUF.as_bytes());
        if response.status() == StatusCode::UNAUTHORIZED {
            return Err(self.explain(server_error(response).await.into()));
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
        self.authorize(self.http.request(method, url))
    }

    /// The HTTP client without a limit on the time until an answer.
    fn patient(&self) -> anyhow::Result<&reqwest::Client> {
        if let Some(http) = self.patient.get() {
            return Ok(http);
        }
        let http = client_builder().build()?;
        Ok(self.patient.get_or_init(|| http))
    }

    /// A request that the server answers only when it is done, within `deadline`.
    fn slow_request(
        &self,
        method: Method,
        url: &str,
        deadline: Duration,
    ) -> anyhow::Result<RequestBuilder> {
        let request = self.patient()?.request(method, url);
        Ok(self.authorize(request).timeout(deadline))
    }

    /// Posts `body` and decodes the answer. The upload may take as long as it needs while it
    /// moves, and the server up to [`ANSWER_TIMEOUT`] after it.
    async fn upload<T: Message + Default>(
        &self,
        url: &str,
        content_type: &str,
        body: Bytes,
    ) -> anyhow::Result<T> {
        while_busy(|| self.try_upload(url, content_type, &body)).await
    }

    async fn try_upload<T: Message + Default>(
        &self,
        url: &str,
        content_type: &str,
        body: &Bytes,
    ) -> anyhow::Result<T> {
        let http = self.patient()?;
        let progress = Arc::new(Mutex::new(UploadProgress {
            moved: Instant::now(),
            done: false,
        }));
        let request = self
            .authorize(http.post(url))
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, body.len())
            .body(upload_body(body, &progress));
        let repeat = |request: &reqwest::Request| {
            let mut again = reqwest::Request::new(request.method().clone(), request.url().clone());
            *again.headers_mut() = request.headers().clone();
            *again.body_mut() = request.body().map(|_| upload_body(body, &progress));
            Some(again)
        };
        let stalled = read_timeout() * UPLOAD_PATIENCE;
        let mut answer = std::pin::pin!(async {
            let response = self.follow(request, repeat, url).await?;
            let response = check(response).await.map_err(|err| self.explain(err))?;
            decode(response, url).await
        });
        loop {
            let UploadProgress { moved, done } = *progress.lock();
            let limit = if done { ANSWER_TIMEOUT } else { stalled };
            tokio::select! {
                result = &mut answer => return result,
                () = tokio::time::sleep_until(moved + limit) => {}
            }
            if progress.lock().moved != moved {
                continue;
            }
            let limit = limit.as_secs_f64();
            if done {
                bail!("{url} gave no answer within {limit} s of the upload");
            }
            bail!("the upload to {url} stalled: it took no data for {limit} s");
        }
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        match &self.credential {
            None => request,
            Some(Credential::Bearer { token }) => request.bearer_auth(token),
            Some(Credential::Basic { username, password }) => {
                request.basic_auth(username, Some(password))
            }
        }
    }

    /// `err` with what to do about it, if it is a server error that a command can't explain better.
    fn explain(&self, err: anyhow::Error) -> anyhow::Error {
        match err.downcast_ref::<ServerError>() {
            Some(server)
                if server.code == error_code::PROJECT_ID_MISMATCH && self.project_id.is_some() =>
            {
                err.context(format!(
                    "{} is now a different project than the one the remote was set up with; if \
                     that is the one you want, run `shl remote set-url`",
                    self.url()
                ))
            }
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
        self.follow(request, reqwest::Request::try_clone, url).await
    }

    /// [`Self::execute`] for a request that `repeat` copies.
    async fn follow(
        &self,
        request: RequestBuilder,
        repeat: impl Fn(&reqwest::Request) -> Option<reqwest::Request>,
        url: &str,
    ) -> anyhow::Result<reqwest::Response> {
        let (http, request) = request.build_split();
        let mut request = request.with_context(|| format!("invalid request to {url}"))?;
        for _ in 0..=MAX_REDIRECTS {
            let again = repeat(&request);
            let response = http
                .execute(request)
                .await
                .with_context(|| format!("failed to reach {url}"))?;
            let Some(target) = redirect_target(&response)? else {
                return Ok(response);
            };
            let mut next =
                again.with_context(|| format!("cannot repeat the request to {url} at {target}"))?;
            redirect_request(&mut next, response.status(), target, &self.server);
            request = next;
        }
        bail!("too many redirects from {url}")
    }

    async fn send(&self, request: RequestBuilder, url: &str) -> anyhow::Result<reqwest::Response> {
        let response = self.execute(request, url).await?;
        check(response).await.map_err(|err| self.explain(err))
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
        let response = self.post_raw(url, request.encode_to_vec()).await?;
        decode(response, url).await
    }

    async fn post_raw(&self, url: &str, body: Vec<u8>) -> anyhow::Result<reqwest::Response> {
        let request = self
            .request(Method::POST, url)
            .header(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF)
            .body(body);
        self.send(request, url).await
    }

    /// The URL of a protocol endpoint of the project, guarded with the project ID of
    /// [`Self::for_project_id`].
    fn project_url(&self, endpoint: &str) -> String {
        let mut url = project_api_url(&self.server, &self.project_path, endpoint);
        if let Some(id) = &self.project_id {
            url.push_str("?project_id=");
            url.push_str(id);
        }
        url
    }

    /// [`Self::project_url`], guarded with `project_id`.
    fn url_of_project(&self, endpoint: &str, project_id: &[u8]) -> String {
        let url = project_api_url(&self.server, &self.project_path, endpoint);
        format!("{url}?project_id={}", hex::encode(project_id))
    }

    fn api_url(&self, suffix: &str, query: &[(&str, String)]) -> anyhow::Result<String> {
        with_query(&format!("{}{API_PREFIX}{suffix}", self.server), query)
    }

    pub async fn server_info(&self) -> anyhow::Result<pb::ServerInfo> {
        self.get(&self.api_url("/info", &[])?).await
    }

    /// Whether the server advertises `capability`.
    async fn supports(&self, capability: &str) -> anyhow::Result<bool> {
        let info = self.server_info().await?;
        Ok(info.capabilities.iter().any(|known| known == capability))
    }

    /// Whether the server hosts proposals.
    pub async fn supports_proposals(&self) -> anyhow::Result<bool> {
        self.supports(CAPABILITY_PROPOSALS).await
    }

    /// Whether the server schedules the deletion of a project, rather than
    /// deleting it at once.
    pub async fn schedules_deletion(&self) -> anyhow::Result<bool> {
        self.supports(CAPABILITY_SCHEDULED_DELETION).await
    }

    /// Returns `None` if the project does not exist.
    pub async fn project_info(&self) -> anyhow::Result<Option<pb::ProjectInfo>> {
        match self.get(&self.project_url("")).await {
            Ok(info) => Ok(Some(info)),
            Err(err) if is_server_error(&err, error_code::PROJECT_NOT_FOUND) => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub async fn create_project(
        &self,
        request: &pb::CreateProjectRequest,
    ) -> anyhow::Result<pb::ProjectInfo> {
        self.post(&self.project_url(""), request).await
    }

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

    /// Schedules the deletion of the project; a pending one keeps its date.
    /// Fails with `project_id_mismatch` if the project has another ID than
    /// `project_id`.
    pub async fn delete_project(&self, project_id: &[u8]) -> anyhow::Result<pb::ProjectDeletion> {
        let url = self.url_of_project("", project_id);
        let response = self.send(self.request(Method::DELETE, &url), &url).await?;
        decode(response, &url).await
    }

    /// Cancels the scheduled deletion of the project, if any, guarded like
    /// [`Client::delete_project`].
    pub async fn cancel_deletion(&self, project_id: &[u8]) -> anyhow::Result<()> {
        let url = self.url_of_project("deletion", project_id);
        self.send(self.request(Method::DELETE, &url), &url).await?;
        Ok(())
    }

    /// A page of the projects whose path starts with `prefix`, after `after`.
    pub async fn list_projects(
        &self,
        prefix: &str,
        after: &str,
    ) -> anyhow::Result<pb::ProjectList> {
        let mut query = Vec::new();
        if !prefix.is_empty() {
            query.push(("prefix", prefix.to_owned()));
        }
        if !after.is_empty() {
            query.push(("after", after.to_owned()));
        }
        query.push(("limit", PROJECTS_PER_PAGE.to_string()));
        self.get(&self.api_url("/projects", &query)?).await
    }

    pub async fn view(&self) -> anyhow::Result<pb::View> {
        self.get(&self.project_url("view")).await
    }

    /// The refs after the operation `op_seq`. An older server gives those of now.
    pub async fn view_at(&self, op_seq: u64) -> anyhow::Result<pb::View> {
        let query = [("op", op_seq.to_string())];
        self.get(&with_query(&self.project_url("view"), &query)?)
            .await
    }

    /// The last `limit` operations, newest first.
    pub async fn ops(&self, limit: u64) -> anyhow::Result<pb::OperationLog> {
        let query = [("limit", limit.to_string())];
        self.get(&with_query(&self.project_url("ops"), &query)?)
            .await
    }

    /// Asks which of `ids` the server has.
    pub async fn has(&self, ids: &[Bytes]) -> anyhow::Result<Vec<bool>> {
        let url = self.project_url("has");
        let mut result = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(MAX_HAS_IDS) {
            let request = pb::HasRequest {
                commit_ids: chunk.to_vec(),
            };
            let response: pb::HasResponse =
                while_busy(async || self.post(&url, &request).await).await?;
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
        pack: Bytes,
        bases: &[String],
    ) -> anyhow::Result<pb::PackUploadResponse> {
        let query: Vec<_> = bases.iter().map(|id| ("base", id.clone())).collect();
        let url = with_query(&self.project_url("packs"), &query)?;
        self.upload(&url, CONTENT_TYPE_PACK, pack).await
    }

    /// Returns the evaluated push, accepted or not.
    pub async fn push(&self, request: &pb::PushRequest) -> anyhow::Result<pb::PushResponse> {
        let url = self.project_url("push");
        let body = request.encode_to_vec().into();
        self.upload(&url, CONTENT_TYPE_PROTOBUF, body).await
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
        let send = || while_busy(async || self.post_raw(&url, body.clone()).await);
        let response = match send().await {
            Err(err) if is_server_error(&err, error_code::CLONE_EXPIRED) => send().await?,
            result => result?,
        };
        Ok(FetchBody { response })
    }

    /// `{server}/api/v1/projects/{owner}/{name}/{resource}`.
    fn rest_url(&self, resource: &str) -> String {
        rest::rest_url(
            &self.server,
            &format!("projects/{}/{resource}", self.project_path),
        )
    }

    /// Sends a REST request and decodes its JSON response.
    async fn rest<T: DeserializeOwned>(
        &self,
        request: RequestBuilder,
        url: &str,
    ) -> anyhow::Result<T> {
        let request = request.header(header::ACCEPT, "application/json");
        let response = self.send(request, url).await?;
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("failed to read the response from {url}"))?;
        serde_json::from_slice(&bytes).with_context(|| format!("malformed response from {url}"))
    }

    async fn rest_get<T: DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        self.rest(self.request(Method::GET, url), url).await
    }

    /// Sends `body` as JSON.
    async fn rest_json<T: DeserializeOwned>(
        &self,
        method: Method,
        url: &str,
        body: &impl Serialize,
    ) -> anyhow::Result<T> {
        self.rest(self.request(method, url).json(body), url).await
    }

    /// Posts `body` as JSON. The server answers when it is done, within `deadline`.
    async fn rest_slow<T: DeserializeOwned>(
        &self,
        url: &str,
        body: &impl Serialize,
        deadline: Duration,
    ) -> anyhow::Result<T> {
        let request = self.slow_request(Method::POST, url, deadline)?;
        self.rest(request.json(body), url).await
    }

    /// Posts `body`, which names uploaded commits. The server checks them, like for a push.
    async fn rest_commits<T: DeserializeOwned>(
        &self,
        url: &str,
        body: &impl Serialize,
    ) -> anyhow::Result<T> {
        while_busy(async || self.rest_slow(url, body, ANSWER_TIMEOUT).await).await
    }

    /// Sends a REST request whose response has no body.
    async fn send_rest(&self, request: RequestBuilder, url: &str) -> anyhow::Result<()> {
        let request = request.header(header::ACCEPT, "application/json");
        self.send(request, url).await?;
        Ok(())
    }

    /// Every proposal `query` matches, most recently updated first.
    pub async fn proposals(&self, query: &ProposalQuery) -> anyhow::Result<Vec<ProposalSummary>> {
        let url = self.rest_url("proposals");
        let mut query = query.clone();
        let mut proposals = Vec::new();
        loop {
            let request = self.request(Method::GET, &url).query(&query);
            let page: rest::ProposalPage = self.rest(request, &url).await?;
            let more = page.more && !page.proposals.is_empty();
            query.offset += page.proposals.len() as u64;
            proposals.extend(page.proposals);
            if !more {
                return Ok(proposals);
            }
        }
    }

    pub async fn proposal(&self, number: u64) -> anyhow::Result<ProposalDetail> {
        self.rest_get(&self.rest_url(&format!("proposals/{number}")))
            .await
    }

    pub async fn create_proposal(
        &self,
        request: &CreateProposal,
    ) -> anyhow::Result<ProposalDetail> {
        self.rest_commits(&self.rest_url("proposals"), request)
            .await
    }

    pub async fn patch_proposal(
        &self,
        number: u64,
        patch: &ProposalPatch,
    ) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url(&format!("proposals/{number}"));
        self.rest_json(Method::PATCH, &url, patch).await
    }

    /// Adds a cut point at `change_id` (reverse hex) to proposal `#number`.
    pub async fn set_proposal_cut(
        &self,
        number: u64,
        change_id: &str,
    ) -> anyhow::Result<ProposalDetail> {
        let url = self.rest_url(&format!("proposals/{number}/cuts/{change_id}"));
        self.rest_json(Method::PUT, &url, &serde_json::json!({}))
            .await
    }

    /// The links of proposal `#number`, in both directions.
    pub async fn proposal_links(&self, number: u64) -> anyhow::Result<ProposalLinks> {
        self.rest_get(&self.rest_url(&format!("proposals/{number}/links")))
            .await
    }

    /// The Shelter flake inputs pinned by proposal `#number` (`GET …/proposals/{number}/pins`).
    pub async fn proposal_pins(&self, number: u64) -> anyhow::Result<ProposalPinsView> {
        self.rest_get(&self.rest_url(&format!("proposals/{number}/pins")))
            .await
    }

    /// The project's Nix binary cache substituter URL.
    pub fn nix_cache_url(&self) -> String {
        self.rest_url("nix-cache")
    }

    /// Fetches the project's Nix binary cache signing public key (`GET …/nix-cache/public-key`).
    pub async fn nix_cache_public_key(&self) -> anyhow::Result<String> {
        let url = self.rest_url("nix-cache/public-key");
        let response = self.send(self.request(Method::GET, &url), &url).await?;
        let body = response
            .text()
            .await
            .context("failed to read nix-cache public key")?;
        let key = body.trim().to_owned();
        if key.is_empty() {
            bail!("server returned an empty nix-cache public key");
        }
        Ok(key)
    }

    /// Starts a scratch CI run (`POST …/scratch-runs`).
    pub async fn create_scratch_run(
        &self,
        payload: &crate::ci::CreateScratchPayload,
    ) -> anyhow::Result<crate::ci::ScratchRunResponse> {
        self.rest_commits(&self.rest_url("scratch-runs"), payload)
            .await
    }

    /// Fetches status and log of scratch run `id` (`GET …/scratch-runs/{id}`).
    pub async fn get_scratch_run(&self, id: i64) -> anyhow::Result<crate::ci::ScratchRunResponse> {
        self.rest_get(&self.rest_url(&format!("scratch-runs/{id}")))
            .await
    }

    /// Adds a link to proposal `#number`; returns its links.
    pub async fn add_proposal_link(
        &self,
        number: u64,
        link: &AddProposalLink,
    ) -> anyhow::Result<ProposalLinks> {
        let url = self.rest_url(&format!("proposals/{number}/links"));
        self.rest_json(Method::POST, &url, link).await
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

    /// `{server}/api/v1/user/{segments…}`.
    fn user_url(&self, segments: &[&str]) -> anyhow::Result<String> {
        let url = rest::rest_url(&self.server, "user");
        with_segments(&url, segments.iter().copied())
    }

    /// `…/projects/{owner}/{name}/collaborators[/{username}]`. With `project_id`, the server
    /// answers only if that is the project at the path (`409 project_id_mismatch`).
    fn collaborators_url(
        &self,
        username: Option<&str>,
        project_id: Option<&[u8]>,
    ) -> anyhow::Result<String> {
        let url = with_segments(&self.rest_url("collaborators"), username)?;
        let guard = project_id.map(|id| ("project_id", hex::encode(id)));
        with_query(&url, guard.as_slice())
    }

    pub async fn collaborators(&self, project_id: Option<&[u8]>) -> anyhow::Result<Collaborators> {
        self.rest_get(&self.collaborators_url(None, project_id)?)
            .await
    }

    pub async fn invite_collaborator(
        &self,
        project_id: Option<&[u8]>,
        username: &str,
        role: ProjectRole,
    ) -> anyhow::Result<Collaborator> {
        let url = self.collaborators_url(None, project_id)?;
        let body = InviteCollaborator {
            username: username.to_owned(),
            role,
        };
        self.rest_json(Method::POST, &url, &body).await
    }

    pub async fn change_collaborator(
        &self,
        project_id: Option<&[u8]>,
        username: &str,
        role: ProjectRole,
    ) -> anyhow::Result<Collaborator> {
        let url = self.collaborators_url(Some(username), project_id)?;
        let body = ChangeCollaborator { role };
        self.rest_json(Method::PATCH, &url, &body).await
    }

    /// Removes a collaborator or cancels an open invite; returns whom.
    pub async fn remove_collaborator(
        &self,
        project_id: Option<&[u8]>,
        username: &str,
    ) -> anyhow::Result<Collaborator> {
        let url = self.collaborators_url(Some(username), project_id)?;
        self.rest(self.request(Method::DELETE, &url), &url).await
    }

    /// Takes the caller off the project's collaborators.
    pub async fn leave_project(&self, project_id: Option<&[u8]>) -> anyhow::Result<()> {
        let url = self.collaborators_url(Some(rest::COLLABORATOR_CALLER), project_id)?;
        self.send_rest(self.request(Method::DELETE, &url), &url)
            .await
    }

    /// The caller's open invites, newest first.
    pub async fn project_invites(&self) -> anyhow::Result<Vec<ProjectInvite>> {
        self.rest_get(&self.user_url(&["project-invites"])?).await
    }

    pub async fn answer_project_invite(&self, id: &str, accept: bool) -> anyhow::Result<()> {
        let url = self.user_url(&["project-invites", id])?;
        let request = self.request(Method::POST, &url);
        self.send_rest(request.json(&AnswerInvite { accept }), &url)
            .await
    }

    pub async fn signing_keys(&self) -> anyhow::Result<Vec<SigningKey>> {
        self.rest_get(&self.user_url(&["signing-keys"])?).await
    }

    /// What to sign with a key before [`Self::add_signing_key`].
    pub async fn signing_key_challenge(&self) -> anyhow::Result<SigningKeyChallenge> {
        self.rest_get(&self.user_url(&["signing-keys", "challenge"])?)
            .await
    }

    /// Registers the key that signed the challenge as a signing key of the
    /// caller.
    pub async fn add_signing_key(&self, body: &AddSigningKey) -> anyhow::Result<SigningKey> {
        let url = self.user_url(&["signing-keys"])?;
        self.rest_json(Method::POST, &url, body).await
    }

    /// Revokes the API token of this client, if `shl auth login` made it, and
    /// tells whether it did.
    pub async fn end_token(&self) -> anyhow::Result<bool> {
        let url = self.user_url(&["token"])?;
        let ended: EndedToken = self.rest(self.request(Method::DELETE, &url), &url).await?;
        Ok(ended.revoked)
    }

    pub async fn remove_signing_key(&self, id: &str) -> anyhow::Result<()> {
        let url = self.user_url(&["signing-keys", id])?;
        self.send_rest(self.request(Method::DELETE, &url), &url)
            .await
    }

    pub async fn ci_failure_context(&self, job_id: i64) -> anyhow::Result<Value> {
        self.rest_get(&self.rest_url(&format!("ci/jobs/{job_id}/failure-context")))
            .await
    }

    /// Starts a bisect run (`POST …/ci/bisect`).
    pub async fn start_bisect(&self, body: &Value) -> anyhow::Result<Value> {
        self.rest_json(Method::POST, &self.rest_url("ci/bisect"), body)
            .await
    }

    pub async fn bisect(&self, id: i64) -> anyhow::Result<Value> {
        self.rest_get(&self.rest_url(&format!("ci/bisect/{id}")))
            .await
    }

    /// The project's sites (`GET …/sites`).
    pub async fn sites(&self) -> anyhow::Result<Value> {
        self.rest_get(&self.rest_url("sites")).await
    }

    /// Puts an older deployment online (`POST …/sites/rollback`).
    pub async fn roll_back_site(
        &self,
        deployment: i64,
        data: &str,
        untried: bool,
    ) -> anyhow::Result<Value> {
        let body =
            serde_json::json!({ "deployment": deployment, "data": data, "untried": untried });
        // An app with data is tried on a copy before.
        self.rest_slow(&self.rest_url("sites/rollback"), &body, VM_TIMEOUT)
            .await
    }

    /// The data of the app of production, and its backups (`GET …/sites/data`).
    pub async fn app_data(&self) -> anyhow::Result<Value> {
        self.rest_get(&self.rest_url("sites/data")).await
    }

    /// Makes a backup of the data of the app now (`POST …/sites/backup`).
    pub async fn back_up_app_data(&self) -> anyhow::Result<Value> {
        let url = self.rest_url("sites/backup");
        self.rest_slow(&url, &serde_json::json!({}), VM_TIMEOUT)
            .await
    }

    /// Gives the app the data of a backup (`POST …/sites/restore`).
    pub async fn restore_app_data(&self, backup: &str, untried: bool) -> anyhow::Result<Value> {
        let body = serde_json::json!({ "backup": backup, "untried": untried });
        self.rest_slow(&self.rest_url("sites/restore"), &body, VM_TIMEOUT)
            .await
    }

    /// Writes the files of a backup to `out` as `.tar.zst` (`GET …/sites/backups/{id}/files`).
    pub async fn download_app_data(
        &self,
        backup: &str,
        out: &mut (impl std::io::Write + Send),
    ) -> anyhow::Result<()> {
        self.download_within(VM_TIMEOUT, backup, out).await
    }

    /// The same, if the server says nothing for no longer than `silence`.
    async fn download_within(
        &self,
        silence: Duration,
        backup: &str,
        out: &mut (impl std::io::Write + Send),
    ) -> anyhow::Result<()> {
        let url = with_segments(&self.rest_url("sites/backups"), [backup, "files"])?;
        // No limit for all of it: a large one takes long.
        let http = client_builder().read_timeout(silence).build()?;
        let request = self.authorize(http.get(&url));
        let mut files = self.send(request, &url).await?;
        while let Some(piece) = files.chunk().await.context("the download broke off")? {
            out.write_all(&piece).context("failed to write the files")?;
        }
        Ok(())
    }

    /// Puts the site of trunk online, or starts to build it (`POST …/sites/deploy`).
    pub async fn deploy_site(&self) -> anyhow::Result<Value> {
        self.rest_json(Method::POST, &self.rest_url("sites/deploy"), &())
            .await
    }

    /// The newest output of an app (`GET …/sites/log`): of a deployment, of the preview of a proposal, or of
    /// production.
    pub async fn app_log(
        &self,
        preview: Option<i64>,
        deployment: Option<i64>,
    ) -> anyhow::Result<String> {
        let mut url = self.rest_url("sites/log");
        if let Some(number) = preview {
            url.push_str(&format!("?proposal={number}"));
        } else if let Some(id) = deployment {
            url.push_str(&format!("?deployment={id}"));
        }
        let log = self.send(self.request(Method::GET, &url), &url).await?;
        log.text().await.context("failed to read the log")
    }

    /// Stops the app of production or of the preview of a proposal, so that its next visitor starts it
    /// (`POST …/sites/restart`). With `force`, ends one that has been storing its data for very long.
    pub async fn restart_app(&self, preview: Option<i64>, force: bool) -> anyhow::Result<Value> {
        let mut body = serde_json::Map::new();
        if let Some(number) = preview {
            body.insert("proposal".into(), number.into());
        }
        if force {
            body.insert("force".into(), true.into());
        }
        self.rest_json(Method::POST, &self.rest_url("sites/restart"), &body)
            .await
    }

    /// The commit that the revision `rev` names (`GET …/revisions/{rev}`).
    pub async fn resolve(&self, rev: &str) -> anyhow::Result<Value> {
        self.rest_get(&with_segments(&self.rest_url("revisions"), rev.split('/'))?)
            .await
    }

    /// Evaluates a flake attribute in a VM on the server (`POST …/flake/eval`).
    pub async fn flake_eval(&self, body: &Value) -> anyhow::Result<Value> {
        self.rest_slow(&self.rest_url("flake/eval"), body, VM_TIMEOUT)
            .await
    }

    /// `…/ci/jobs/{job_id}/debug-sessions/{segments…}`.
    fn debug_url(&self, job_id: i64, segments: &[&str]) -> anyhow::Result<String> {
        let url = self.rest_url(&format!("ci/jobs/{job_id}/debug-sessions"));
        with_segments(&url, segments.iter().copied())
    }

    pub async fn ci_debug_start(&self, job_id: i64) -> anyhow::Result<Value> {
        let url = self.debug_url(job_id, &[])?;
        self.rest_slow(&url, &serde_json::json!({}), VM_TIMEOUT)
            .await
    }

    /// The live debug sessions of the caller.
    pub async fn ci_debug_sessions(&self, job_id: i64) -> anyhow::Result<Value> {
        self.rest_get(&self.debug_url(job_id, &[])?).await
    }

    /// Runs a command in the VM of session `sid`: `action` is `exec` or `rebuild`, and `body` may
    /// limit the time with `timeout_secs`.
    pub async fn ci_debug_run(
        &self,
        job_id: i64,
        sid: &str,
        action: &str,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let limit = body["timeout_secs"].as_u64().map(Duration::from_secs);
        let deadline = limit.unwrap_or(MAX_COMMAND) + COMMAND_MARGIN;
        let url = self.debug_url(job_id, &[sid, action])?;
        self.rest_slow(&url, body, deadline).await
    }

    /// Saves, rewinds, or promotes session `sid`: `action` is `checkpoint`, `reset`, or `promote`.
    pub async fn ci_debug_change(
        &self,
        job_id: i64,
        sid: &str,
        action: &str,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let url = self.debug_url(job_id, &[sid, action])?;
        self.rest_slow(&url, body, VM_TIMEOUT).await
    }

    fn debug_path_url(
        &self,
        job_id: i64,
        sid: &str,
        action: &str,
        path: &str,
    ) -> anyhow::Result<String> {
        let url = self.debug_url(job_id, &[sid, action])?;
        with_query(&url, &[("path", path.to_owned())])
    }

    /// Reads the file `path` in the VM of session `sid`.
    pub async fn ci_debug_read(&self, job_id: i64, sid: &str, path: &str) -> anyhow::Result<Value> {
        self.rest_get(&self.debug_path_url(job_id, sid, "files", path)?)
            .await
    }

    /// Lists the folder `path` in the VM of session `sid`.
    pub async fn ci_debug_list(&self, job_id: i64, sid: &str, path: &str) -> anyhow::Result<Value> {
        self.rest_get(&self.debug_path_url(job_id, sid, "list", path)?)
            .await
    }

    pub async fn ci_debug_write(
        &self,
        job_id: i64,
        sid: &str,
        path: &str,
        body: &Value,
    ) -> anyhow::Result<Value> {
        let url = self.debug_path_url(job_id, sid, "files", path)?;
        self.rest_json(Method::PUT, &url, body).await
    }

    pub async fn ci_debug_diff(&self, job_id: i64, sid: &str) -> anyhow::Result<Value> {
        let url = self.debug_url(job_id, &[sid, "diff"])?;
        let request = self.slow_request(Method::GET, &url, VM_TIMEOUT)?;
        self.rest(request, &url).await
    }

    pub async fn ci_debug_stop(&self, job_id: i64, sid: &str) -> anyhow::Result<()> {
        let url = self.debug_url(job_id, &[sid])?;
        let request = self.slow_request(Method::DELETE, &url, VM_TIMEOUT)?;
        self.send_rest(request, &url).await
    }

    /// Opens the terminal of a debug VM. The WebSocket goes over an upgraded HTTP request, so it has
    /// the same roots of trust, proxy and credentials as every other one.
    pub async fn ci_debug_tty(
        &self,
        job_id: i64,
        sid: &str,
        cols: u16,
        rows: u16,
        drv_env: Option<&str>,
    ) -> anyhow::Result<WebSocketStream<reqwest::Upgraded>> {
        let base = self.debug_url(job_id, &[sid, "tty"])?;
        let mut query = vec![("cols", cols.to_string()), ("rows", rows.to_string())];
        if let Some(drv) = drv_env {
            query.push(("drv_env", drv.to_owned()));
        }
        let url = with_query(&base, &query)?;
        let key = generate_key();
        // HTTP/2 has no upgrades.
        let http = client_builder().http1_only().build()?;
        let request = self
            .authorize(http.get(&url))
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key);
        let response = self.execute(request, &url).await?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            return Err(self.explain(server_error(response).await.into()));
        }
        let accept = response.headers().get(header::SEC_WEBSOCKET_ACCEPT);
        if accept
            .is_none_or(|accept| accept.as_bytes() != derive_accept_key(key.as_bytes()).as_bytes())
        {
            bail!("{url} did not accept the WebSocket");
        }
        let stream = response.upgrade().await?;
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, None).await)
    }

    /// Deletes scratch run `id`, which stops its check (`DELETE …/scratch-runs/{id}`).
    pub async fn delete_scratch_run(&self, id: i64) -> anyhow::Result<()> {
        let url = self.rest_url(&format!("scratch-runs/{id}"));
        self.send_rest(self.request(Method::DELETE, &url), &url)
            .await
    }

    /// Sends a single JSON-RPC 2.0 MCP request to `{server}/api/v1/mcp`.
    pub async fn mcp_post(&self, body: &Value) -> anyhow::Result<Option<Value>> {
        let url = rest::rest_url(&self.server, "mcp");
        // A tool may boot a VM, or run a command in one.
        let request = self.slow_request(Method::POST, &url, VM_TIMEOUT)?;
        let response = self.send(request.json(body), &url).await?;
        let bytes = response
            .bytes()
            .await
            .with_context(|| format!("failed to read MCP response from {url}"))?;
        if bytes.is_empty() {
            return Ok(None);
        }
        let value = serde_json::from_slice(&bytes)
            .with_context(|| format!("malformed MCP JSON from {url}"))?;
        Ok(Some(value))
    }
}

async fn decode<T: Message + Default>(response: reqwest::Response, url: &str) -> anyhow::Result<T> {
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("failed to read the response from {url}"))?;
    T::decode(bytes).with_context(|| format!("malformed response from {url}"))
}

/// The query of a proposal list (`GET …/proposals`).
#[derive(Clone, Debug, Default, Serialize)]
pub struct ProposalQuery {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<ProposalState>,
    /// A username, or [`rest::AUTHOR_CALLER`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    pub offset: u64,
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

    /// A large backup may take as long as it needs while it comes.
    #[tokio::test]
    async fn a_download_ends_only_after_silence() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for pieces in [10, 5] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await.unwrap();
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n";
                stream.write_all(head.as_bytes()).await.unwrap();
                for _ in 0..pieces {
                    stream.write_all(b"x").await.unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
        let client = Client::new(&server, "alice/project").unwrap();
        let silence = Duration::from_millis(600);
        let mut files = Vec::new();
        client
            .download_within(silence, "abak_1", &mut files)
            .await
            .unwrap();
        assert_eq!(files, b"xxxxxxxxxx");
        let client = Client::new(&server, "alice/project").unwrap();
        let stuck = client.download_within(silence, "abak_1", &mut files);
        let stuck = tokio::time::timeout(Duration::from_secs(3), stuck).await;
        stuck.unwrap().unwrap_err();
    }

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
        for url in [
            "https://host/prefix/nea/shelter+wiki",
            "https://host/prefix/nea/shelter%2Bwiki",
            "https://host/prefix/nea/shelter%2bwiki/",
        ] {
            assert_eq!(
                split_project_url(url).unwrap(),
                (
                    "https://host/prefix".to_owned(),
                    "nea/shelter+wiki".to_owned()
                ),
                "{url}"
            );
        }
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
        assert!(split_project_url("https://host/nea/shelter%252Bwiki").is_err());
        assert!(split_project_url("https://host/nea/shelter%20wiki").is_err());
        assert!(split_project_url("https://host/nea%2Fshelter").is_err());
        assert!(split_project_url("https://host/prefix/nea%2Fshelter").is_err());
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
        assert!(covers(
            "https://host",
            &url("https://host/api/shelter/v1/info")
        ));
        assert!(covers(
            "https://host/shelter",
            &url("https://host/shelter/x?y=1")
        ));
        assert!(covers("https://host/shelter", &url("https://host/shelter")));
        assert!(!covers(
            "https://host/shelter",
            &url("https://host/shelterx/y")
        ));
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
