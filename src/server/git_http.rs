//! Read-only Git Smart HTTP adapter (Protocol v1 and v2).
//!
//! Serves hosted Shelter projects to plain Git clients (`git clone`, `git fetch`, `git ls-remote`,
//! CI checkouts, Cargo, Nix, etc.) without touching the operation log or push invariants:
//!
//! - `GET /{owner}/{name}.git/info/refs?service=git-upload-pack` (and
//!   `/{owner}/{name}/info/refs?service=…`)
//! - `POST /{owner}/{name}.git/git-upload-pack` (and `/{owner}/{name}/git-upload-pack` with
//!   `Content-Type: application/x-git-upload-pack-request`)
//! - `git-receive-pack` is rejected with `403 Forbidden` (read-only; use `shl push`).
//! - A visitor without credentials reads public projects. Any other project, also a missing one,
//!   answers them `401` with `WWW-Authenticate: Basic realm="Shelter"`, so `git` asks for an API
//!   token, the HTTP Basic password (or `Bearer`) of [`ProtocolReader`] ([`serve`]).
//!
//! Because Shelter stores raw Git object bodies in its pack store and `shelter-proto` already
//! provides the commit/tree walker (`Planner`), this module is a thin protocol adapter: it maps
//! bookmarks to `refs/heads/*`, tags to `refs/tags/*`, `default_bookmark` to `HEAD`, negotiates
//! commits against `CommitGraph`, plans missing objects with `Planner`, and streams a Git
//! Packfile v2 built by [`git_pack`]. Conflicted bookmarks and tags have no single target, so
//! they are not advertised. Proposal refs (`pr-N`) are never advertised, and the clone cache key
//! ([`view_key`]) covers bookmarks and tags only, so proposal updates keep cached clones valid.
//!
//! Shallow fetches (`--depth`) are supported; `--shallow-since`, `--shallow-exclude`,
//! `--deepen` and partial clone (`--filter`) are refused with an error the client prints. Full
//! clones are cached in storage per view, like Shelter's own clones.

use std::collections::HashSet;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use percent_encoding::percent_decode_str;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use shelter_proto::pb;
use shelter_proto::walk::ObjectSource;
use shelter_proto::walk::Planner;
use shelter_proto::walk::WalkError;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use treat::RequestContext;
use treat::axum::body::Body;
use treat::axum::extract::Request;
use treat::axum::http::HeaderMap;
use treat::axum::http::HeaderValue;
use treat::axum::http::Method;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::middleware::Next;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;
use treat::extract::FromTreatRequest as _;

use crate::AppState;
use crate::server::access;
use crate::server::api::{self, MAX_QUERY_BODY, MAX_QUERY_ITEMS};
use crate::server::auth::ProtocolReader;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch::CloneSnapshot;
use crate::server::fetch::clone_snapshot;
use crate::server::fetch::view_key;
use crate::server::git_pack;
use crate::server::git_pack::GitObject;
use crate::server::git_pack::PackChunk;
use crate::server::git_pack::PackOptions;
use crate::server::git_pack::git_type;
use crate::server::pkt_line;
use crate::server::pkt_line::{Pkt, PktError};
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::storage::CloneKind;
use crate::server::storage::ProjectPath;
use crate::server::typeid::UserId;
use crate::server::visitors;

const SERVICE_UPLOAD_PACK: &str = "git-upload-pack";
const SERVICE_RECEIVE_PACK: &str = "git-receive-pack";

const CONTENT_TYPE_UPLOAD_PACK_ADVERTISEMENT: &str = "application/x-git-upload-pack-advertisement";
const CONTENT_TYPE_UPLOAD_PACK_REQUEST: &str = "application/x-git-upload-pack-request";
const CONTENT_TYPE_UPLOAD_PACK_RESULT: &str = "application/x-git-upload-pack-result";
const CONTENT_TYPE_RECEIVE_PACK_REQUEST: &str = "application/x-git-receive-pack-request";

const AGENT: &str = concat!("shelter-server/", env!("CARGO_PKG_VERSION"));

/// Maximum payload bytes in a `side-band-64k` packet (65520 - 4 len - 1 band byte).
const SIDEBAND_64K_MAX: usize = 65515;

/// Maximum payload bytes in a legacy `side-band` packet (1000 - 4 len - 1 band byte).
const SIDEBAND_1K_MAX: usize = 995;

/// Git Smart HTTP route matched by [`parse_route`].
#[derive(Debug, PartialEq, Eq)]
enum GitRoute {
    InfoRefs {
        key: ProjectPath,
        service: Option<String>,
    },
    UploadPack {
        key: ProjectPath,
    },
    ReceivePack,
}

/// Answers a read-only Git Smart HTTP request, and passes every other request to `next`.
///
/// A Git request may have the credentials of [`ProtocolReader`]: an API token as HTTP Basic
/// password (what `git` sends from a credential helper or `https://user:token@host/…` URL; the
/// user name is ignored) or as `Authorization: Bearer`, which takes `treat-auth`'s sign-in
/// throttle. A refused request gets the status of the refusal; a `401` also gets
/// `WWW-Authenticate: Basic realm="Shelter"`, so `git` asks its credential helper.
///
/// `git` sends its first request without credentials also when it has some. So a visitor gets the
/// `401` of a project that isn't public before any limit applies, and a `401` instead of a `503`
/// when the limit of the visitors is reached: `git` then comes back as a user, who has none.
pub async fn serve(
    state: &AppState,
    context: &RequestContext,
    request: Request,
    next: Next,
) -> Response {
    let Some(route) = parse_route(
        request.method(),
        request.uri().path(),
        request.uri().query(),
        request.headers(),
    ) else {
        return next.run(request).await;
    };
    let caller = match ProtocolReader::from_treat_request(context, state).await {
        Ok(reader) => reader.0.map(|user| user.id),
        Err(err) => return challenge(err.into_response()),
    };
    let answer = answer(state, caller.as_ref(), route, request).await;
    let mut response = challenge(answer.unwrap_or_else(|refusal| refusal));
    api::keep_private(response.headers_mut());
    response
}

/// The answer to `request`, which matched `route`, or its refusal.
async fn answer(
    state: &AppState,
    caller: Option<&UserId>,
    route: GitRoute,
    request: Request,
) -> Result<Response, Response> {
    let key = match &route {
        GitRoute::ReceivePack => return Err(receive_pack_forbidden()),
        GitRoute::InfoRefs { key, service } => {
            check_service(service.as_deref())?;
            key
        }
        GitRoute::UploadPack { key } => key,
    };
    // Before the body, which a caller without access needn't send, and again after it, which may
    // take long.
    access::check(state, caller, key)
        .await
        .map_err(unreadable)?;
    let (parts, body) = request.into_parts();
    let query = match route {
        GitRoute::UploadPack { .. } => {
            let query = visitors::read_query(state, caller, body).await;
            Some(query.map_err(map_api_error)?)
        }
        _ => None,
    };
    let limit = &state.registry.caches().visitor_transfers;
    let permit = visitors::admit(limit, caller)
        .await
        .map_err(map_api_error)?;
    let project = load_git_project(state, caller, key).await?;
    let response = match &query {
        Some(query) => {
            handle_upload_pack(state, caller, project, &parts.headers, &query.bytes).await?
        }
        None => handle_info_refs(&project, &parts.headers),
    };
    Ok(visitors::hold(state, response, permit))
}

/// `response`, which asks `git` for credentials if it is a `401`.
fn challenge(mut response: Response) -> Response {
    if response.status() == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            HeaderValue::from_static("Basic realm=\"Shelter\""),
        );
    }
    response
}

/// Whether [`serve`] answers `request`.
pub fn is_git(request: &Request) -> bool {
    let uri = request.uri();
    parse_route(request.method(), uri.path(), uri.query(), request.headers()).is_some()
}

/// Treat's own prefixes, which are never project paths.
pub fn is_reserved_prefix(path: &str) -> bool {
    matches!(path, "/api" | "/_treat" | "/assets")
        || path.starts_with("/api/")
        || path.starts_with("/_treat/")
        || path.starts_with("/assets/")
}

/// The project of `repo_path`, two percent-encoded segments of the request path, and whether it
/// had a `.git` suffix. A `+` stays a plus.
fn extract_project_path(repo_path: &str) -> Option<(ProjectPath, bool)> {
    // An encoded slash separates no segments, so the owner and the name need a real one.
    if !repo_path.contains('/') {
        return None;
    }
    let repo_path = percent_decode_str(repo_path).decode_utf8().ok()?;
    let stripped = repo_path.strip_suffix(".git");
    Some((
        ProjectPath::parse(stripped.unwrap_or(&repo_path))?,
        stripped.is_some(),
    ))
}

fn query_service(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "service").then(|| v.to_owned())
    })
}

/// Whether a `POST` to a Git service path is a Git request: a `.git` path always is, and a bare
/// project path is one with the service's request content type, so it never shadows a page.
fn is_git_post(had_git_suffix: bool, headers: &HeaderMap, content_type: &str) -> bool {
    had_git_suffix
        || headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.trim().starts_with(content_type))
}

fn parse_route(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
) -> Option<GitRoute> {
    if is_reserved_prefix(path) {
        return None;
    }
    let trimmed = path.strip_prefix('/')?;
    if method == Method::GET
        && let Some(repo_path) = trimmed.strip_suffix("/info/refs")
    {
        let (key, had_git_suffix) = extract_project_path(repo_path)?;
        let service = query_service(query);
        if !had_git_suffix && service.is_none() {
            return None;
        }
        return Some(GitRoute::InfoRefs { key, service });
    }
    if method != Method::POST {
        return None;
    }
    for (suffix, content_type) in [
        ("/git-upload-pack", CONTENT_TYPE_UPLOAD_PACK_REQUEST),
        ("/git-receive-pack", CONTENT_TYPE_RECEIVE_PACK_REQUEST),
    ] {
        let Some(repo_path) = trimmed.strip_suffix(suffix) else {
            continue;
        };
        let (key, had_git_suffix) = extract_project_path(repo_path)?;
        if !is_git_post(had_git_suffix, headers, content_type) {
            return None;
        }
        return Some(if content_type == CONTENT_TYPE_UPLOAD_PACK_REQUEST {
            GitRoute::UploadPack { key }
        } else {
            GitRoute::ReceivePack
        });
    }
    None
}

fn wants_protocol_v2(headers: &HeaderMap) -> bool {
    headers
        .get_all("git-protocol")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(':'))
        .any(|token| token.trim() == "version=2")
}

fn plain_error(status: StatusCode, message: impl std::fmt::Display) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        format!("{message}\n"),
    )
        .into_response()
}

fn bad_request(message: impl std::fmt::Display) -> Response {
    plain_error(StatusCode::BAD_REQUEST, message)
}

fn receive_pack_forbidden() -> Response {
    plain_error(
        StatusCode::FORBIDDEN,
        "git-receive-pack is not supported; Shelter Git HTTP is read-only (use `shl push`)",
    )
}

fn map_api_error(mut err: ApiError) -> Response {
    let busy = err.code == visitors::BUSY;
    if busy {
        // For the credentials that `git` keeps back ([`serve`]).
        err.status = StatusCode::UNAUTHORIZED;
    }
    if err.status.is_server_error() {
        tracing::error!(code = err.code, "git-http error: {}", err.message);
    }
    let mut response = plain_error(err.status, err.message);
    if busy {
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, visitors::RETRY_AFTER);
    }
    response
}

/// The answer to a request for a project that the caller can't read.
fn unreadable(err: ApiError) -> Response {
    if err.status == StatusCode::NOT_FOUND {
        plain_error(StatusCode::NOT_FOUND, "repository not found")
    } else {
        map_api_error(err)
    }
}

async fn load_git_project(
    state: &AppState,
    caller: Option<&UserId>,
    key: &ProjectPath,
) -> Result<Arc<Project>, Response> {
    let project = access::project(state, caller, key)
        .await
        .map_err(unreadable)?;
    project.refresh().await.map_err(map_api_error)?;
    let format = project.format();
    if format.name != shelter_proto::git::FORMAT_NAME || format.object_id_length != 20 {
        return Err(bad_request(format!(
            "project {key} uses unsupported object format {:?} ({}-byte ids)",
            format.name, format.object_id_length
        )));
    }
    Ok(project)
}

/// Resolved Git refs of a project snapshot.
struct ProjectRefs {
    /// Target of `HEAD` (`refs/heads/<default_bookmark>`), even if unborn.
    head_symref: String,
    /// Commit ID that `HEAD` points to, if `default_bookmark` exists.
    head_oid: Option<Bytes>,
    /// All non-HEAD refs sorted by refname: `refs/heads/*`, then `refs/tags/*`.
    refs: Vec<(String, Bytes)>,
}

fn collect_refs(project: &Project, view: &pb::View) -> ProjectRefs {
    let default_bookmark = &project.config.default_bookmark;
    let mut head_oid = None;
    let mut refs = Vec::with_capacity(view.bookmarks.len() + view.tags.len());
    for (prefix, list) in [("refs/heads/", &view.bookmarks), ("refs/tags/", &view.tags)] {
        for r in list {
            let Some(id) = r.target.as_ref().and_then(|t| t.as_normal()) else {
                continue;
            };
            if prefix == "refs/heads/" && r.name == *default_bookmark {
                head_oid = Some(id.clone());
            }
            refs.push((format!("{prefix}{}", r.name), id.clone()));
        }
    }
    refs.sort_by(|a, b| a.0.cmp(&b.0));
    ProjectRefs {
        head_symref: format!("refs/heads/{default_bookmark}"),
        head_oid,
        refs,
    }
}

/// Refuses `info/refs` for every service but the read-only one.
fn check_service(service: Option<&str>) -> Result<(), Response> {
    match service {
        Some(SERVICE_UPLOAD_PACK) => Ok(()),
        Some(SERVICE_RECEIVE_PACK) => Err(receive_pack_forbidden()),
        Some(other) => Err(plain_error(
            StatusCode::FORBIDDEN,
            format!("unsupported git service {other:?}"),
        )),
        None => Err(plain_error(
            StatusCode::FORBIDDEN,
            "dumb HTTP protocol is not supported; use Smart HTTP (?service=git-upload-pack)",
        )),
    }
}

/// `GET /{path}[.git]/info/refs?service=git-upload-pack`.
fn handle_info_refs(project: &Project, headers: &HeaderMap) -> Response {
    let mut out = Vec::new();
    pkt_line::push_line(&mut out, b"# service=git-upload-pack\n");
    pkt_line::push_flush(&mut out);

    if wants_protocol_v2(headers) {
        pkt_line::push_line(&mut out, b"version 2\n");
        pkt_line::push_fmt(&mut out, format_args!("agent={AGENT}\n"));
        pkt_line::push_line(&mut out, b"ls-refs=unborn\n");
        pkt_line::push_line(&mut out, b"fetch=shallow wait-for-done\n");
        pkt_line::push_line(&mut out, b"object-format=sha1\n");
        pkt_line::push_flush(&mut out);
    } else {
        let project_refs = collect_refs(project, &project.current_view());
        let mut caps = String::from(
            "multi_ack multi_ack_detailed thin-pack side-band side-band-64k ofs-delta shallow \
             no-progress include-tag",
        );
        if project_refs.head_oid.is_some() {
            caps.push_str(" symref=HEAD:");
            caps.push_str(&project_refs.head_symref);
        }
        caps.push_str(" object-format=sha1 agent=");
        caps.push_str(AGENT);

        let mut refs = project_refs.head_oid.iter().map(|oid| ("HEAD", oid)).chain(
            project_refs
                .refs
                .iter()
                .map(|(name, oid)| (name.as_str(), oid)),
        );
        match refs.next() {
            Some((name, oid)) => {
                let oid = hex::encode(oid);
                pkt_line::push_fmt(&mut out, format_args!("{oid} {name}\0{caps}\n"));
            }
            None => {
                let zero = "0".repeat(40);
                pkt_line::push_fmt(&mut out, format_args!("{zero} capabilities^{{}}\0{caps}\n"));
            }
        }
        for (name, oid) in refs {
            pkt_line::push_fmt(&mut out, format_args!("{} {name}\n", hex::encode(oid)));
        }
        pkt_line::push_flush(&mut out);
    }

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(CONTENT_TYPE_UPLOAD_PACK_ADVERTISEMENT),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            ),
        ],
        out,
    )
        .into_response()
}

/// `POST /{path}[.git]/git-upload-pack`.
async fn handle_upload_pack(
    state: &AppState,
    caller: Option<&UserId>,
    project: Arc<Project>,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<Response, Response> {
    let body = unpack(headers, body)?;
    let packets = pkt_line::parse(&body, MAX_QUERY_ITEMS).map_err(|err| match err {
        PktError::TooMany(_) => plain_error(StatusCode::PAYLOAD_TOO_LARGE, err),
        err => bad_request(err),
    })?;
    Ok(if wants_protocol_v2(headers) {
        handle_v2_command(state, caller, project, &packets).await
    } else {
        handle_v1_upload_pack(state, caller, project, &packets).await
    })
}

/// The refusal of a wanted commit that the project doesn't have, or that the caller may not have.
fn unknown_want(id: &[u8]) -> Response {
    err_response(format!(
        "upload-pack: not our ref {}; the project changed since its refs were listed, run the \
         command again",
        hex::encode(id)
    ))
}

/// The body of a `git-upload-pack` request, decompressed if it has to be, up to
/// [`MAX_QUERY_BODY`] bytes.
fn unpack(headers: &HeaderMap, body: &Bytes) -> Result<Bytes, Response> {
    let is_gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("gzip") || v.eq_ignore_ascii_case("x-gzip")
        });
    if !is_gzip {
        return Ok(body.clone());
    }
    match gunzip(body, MAX_QUERY_BODY as usize) {
        Ok(Some(unpacked)) => Ok(unpacked.into()),
        Ok(None) => Err(map_api_error(api::body_too_large(MAX_QUERY_BODY))),
        Err(err) => Err(bad_request(format!("invalid gzip body: {err}"))),
    }
}

/// Decompresses `input`; `None` once that takes more than `max_bytes`.
fn gunzip(input: &[u8], max_bytes: usize) -> Result<Option<Vec<u8>>, &'static str> {
    let mut inflate = zlib_rs::Inflate::new(true, 16 + 15);
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut in_pos = 0usize;
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[in_pos..], &mut chunk, zlib_rs::InflateFlush::NoFlush)
            .map_err(|err| err.as_str())?;
        let consumed = (inflate.total_in() - before_in) as usize;
        let produced = (inflate.total_out() - before_out) as usize;
        in_pos += consumed;
        if out.len().saturating_add(produced) > max_bytes {
            return Ok(None);
        }
        out.extend_from_slice(&chunk[..produced]);
        match status {
            zlib_rs::Status::StreamEnd => return Ok(Some(out)),
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return Err("truncated gzip stream");
                }
            }
        }
    }
}

fn upload_pack_response(body: Body) -> Response {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(CONTENT_TYPE_UPLOAD_PACK_RESULT),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-cache"),
            ),
        ],
        body,
    )
        .into_response()
}

/// A refusal the user should see: an `ERR` packet, which Git prints as
/// `remote error: <message>` (an HTTP error status only shows the status).
fn err_response(message: impl std::fmt::Display) -> Response {
    let mut out = Vec::new();
    pkt_line::push_fmt(&mut out, format_args!("ERR {message}\n"));
    upload_pack_response(Body::from(out))
}

/// The text of a data packet without its trailing LF; a control packet or non-UTF-8 data is a
/// `400` naming `what`.
fn data_line<'a>(pkt: &Pkt<'a>, what: &str) -> Result<&'a str, Response> {
    match *pkt {
        Pkt::Data(data) => std::str::from_utf8(pkt_line::strip_lf(data))
            .map_err(|_| bad_request(format!("non-UTF-8 {what}"))),
        Pkt::Flush | Pkt::Delim | Pkt::ResponseEnd => {
            Err(bad_request(format!("unexpected control packet in {what}")))
        }
    }
}

/// A fetch request (protocol v1 or v2).
#[derive(Default)]
struct FetchArgs {
    wants: Vec<Bytes>,
    haves: Vec<Bytes>,
    /// The client's shallow commits (`shallow <oid>`), whose parents it lacks.
    shallow: Vec<Bytes>,
    /// `deepen <depth>`.
    depth: Option<u32>,
    done: bool,
    thin_pack: bool,
    ofs_delta: bool,
}

impl FetchArgs {
    /// Parses a `have`, `shallow`, `deepen*`, `filter` or `done` line.
    /// Returns `false` for other lines.
    fn parse_line(&mut self, line: &str) -> Result<bool, Response> {
        if let Some(hex) = line.strip_prefix("have ") {
            self.haves.push(parse_oid(hex)?);
        } else if let Some(hex) = line.strip_prefix("shallow ") {
            self.shallow.push(parse_oid(hex)?);
        } else if let Some(depth) = line.strip_prefix("deepen ") {
            match depth.parse::<u32>() {
                Ok(depth) if depth > 0 => self.depth = Some(depth),
                _ => return Err(err_response(format!("invalid depth {depth:?}"))),
            }
        } else if let Some(rest) = ["deepen-since ", "deepen-not "]
            .into_iter()
            .find_map(|prefix| line.strip_prefix(prefix).map(|_| prefix.trim_end()))
            .or((line == "deepen-relative").then_some(line))
        {
            return Err(err_response(format!(
                "{rest} is not supported (--shallow-since, --shallow-exclude, --deepen); use --depth"
            )));
        } else if line.starts_with("filter ") {
            return Err(err_response("partial clone (--filter) is not supported"));
        } else if line == "done" {
            self.done = true;
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}

/// Handles a Protocol v2 `POST .../git-upload-pack` request (`ls-refs` or `fetch`).
async fn handle_v2_command(
    state: &AppState,
    caller: Option<&UserId>,
    project: Arc<Project>,
    packets: &[Pkt<'_>],
) -> Response {
    let mut command: Option<&str> = None;
    let mut packets = packets.iter();
    for pkt in packets.by_ref() {
        match pkt {
            Pkt::Delim | Pkt::Flush => break,
            Pkt::ResponseEnd => {
                return bad_request("unexpected response-end packet in v2 request");
            }
            Pkt::Data(_) => {
                let line = match data_line(pkt, "v2 header line") {
                    Ok(line) => line,
                    Err(resp) => return resp,
                };
                if let Some(cmd) = line.strip_prefix("command=") {
                    command = Some(cmd);
                } else if let Some(fmt) = line.strip_prefix("object-format=")
                    && fmt != "sha1"
                {
                    return bad_request(format!("unsupported object-format {fmt:?}"));
                }
            }
        }
    }

    let mut args = Vec::new();
    for pkt in packets.take_while(|pkt| **pkt != Pkt::Flush) {
        match data_line(pkt, "v2 arguments") {
            Ok(line) => args.push(line),
            Err(resp) => return resp,
        }
    }

    match command {
        Some("ls-refs") => handle_v2_ls_refs(&project, &args),
        Some("fetch") => handle_v2_fetch(state, caller, project, &args).await,
        Some(other) => bad_request(format!("unsupported protocol v2 command {other:?}")),
        None => bad_request("missing protocol v2 command"),
    }
}

fn handle_v2_ls_refs(project: &Project, args: &[&str]) -> Response {
    let mut symrefs = false;
    let mut unborn = false;
    let mut prefixes: Vec<&str> = Vec::new();
    for &arg in args {
        match arg {
            "symrefs" => symrefs = true,
            "unborn" => unborn = true,
            // Shelter tags point directly to commits (lightweight tags); nothing to peel.
            "peel" => {}
            _ => {
                if let Some(prefix) = arg.strip_prefix("ref-prefix ") {
                    prefixes.push(prefix);
                }
            }
        }
    }

    let matches_prefix = |name: &str| -> bool {
        prefixes.is_empty() || prefixes.iter().any(|prefix| name.starts_with(prefix))
    };

    let project_refs = collect_refs(project, &project.current_view());
    let mut out = Vec::new();

    if matches_prefix("HEAD") {
        let head = match &project_refs.head_oid {
            Some(oid) => Some(hex::encode(oid)),
            None => unborn.then(|| "unborn".to_owned()),
        };
        if let Some(head) = head {
            let (symref, target) = if symrefs {
                (" symref-target:", project_refs.head_symref.as_str())
            } else {
                ("", "")
            };
            pkt_line::push_fmt(&mut out, format_args!("{head} HEAD{symref}{target}\n"));
        }
    }

    for (name, oid) in &project_refs.refs {
        if matches_prefix(name) {
            pkt_line::push_fmt(&mut out, format_args!("{} {name}\n", hex::encode(oid)));
        }
    }
    pkt_line::push_flush(&mut out);

    upload_pack_response(Body::from(out))
}

async fn handle_v2_fetch(
    state: &AppState,
    caller: Option<&UserId>,
    project: Arc<Project>,
    lines: &[&str],
) -> Response {
    let mut args = FetchArgs::default();
    let mut wait_for_done = false;
    for &line in lines {
        if let Some(hex_oid) = line.strip_prefix("want ") {
            match parse_oid(hex_oid) {
                Ok(oid) => args.wants.push(oid),
                Err(response) => return response,
            }
        } else if line == "thin-pack" {
            args.thin_pack = true;
        } else if line == "ofs-delta" {
            args.ofs_delta = true;
        } else if line == "wait-for-done" {
            wait_for_done = true;
        } else {
            match args.parse_line(line) {
                Ok(true) => {}
                // `no-progress`, `include-tag` (tags are lightweight) and unknown lines.
                Ok(false) => {}
                Err(resp) => return resp,
            }
        }
    }

    let negotiation = match negotiate_for(state, caller, &project, &args).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let mut out = Vec::new();
    if !args.done {
        pkt_line::push_line(&mut out, b"acknowledgments\n");
        if negotiation.common_haves.is_empty() {
            pkt_line::push_line(&mut out, b"NAK\n");
        } else {
            for oid in &negotiation.common_haves {
                pkt_line::push_fmt(&mut out, format_args!("ACK {}\n", hex::encode(oid)));
            }
        }
        if !negotiation.ready || wait_for_done {
            pkt_line::push_flush(&mut out);
            return upload_pack_response(Body::from(out));
        }
        // Enough is known in common: send the pack without waiting for `done`.
        pkt_line::push_line(&mut out, b"ready\n");
        pkt_line::push_delim(&mut out);
    }
    if args.depth.is_some() || !args.shallow.is_empty() {
        pkt_line::push_line(&mut out, b"shallow-info\n");
        negotiation.write_shallow_update(&mut out);
        pkt_line::push_delim(&mut out);
    }
    pkt_line::push_line(&mut out, b"packfile\n");
    send_pack(project, &args, negotiation, out, PackFraming::SideBand64k).await
}

/// Handles a Protocol v1 `POST .../git-upload-pack` request.
async fn handle_v1_upload_pack(
    state: &AppState,
    caller: Option<&UserId>,
    project: Arc<Project>,
    packets: &[Pkt<'_>],
) -> Response {
    let mut args = FetchArgs::default();
    let mut side_band_64k = false;
    let mut side_band = false;
    let mut multi_ack = false;
    let mut multi_ack_detailed = false;

    // Want lines (the first may carry client capabilities), then `shallow` and `deepen` lines,
    // up to a flush.
    let mut packets = packets.iter().peekable();
    while let Some(pkt) = packets.next_if(|pkt| **pkt != Pkt::Flush) {
        let line = match data_line(pkt, "want line") {
            Ok(line) => line,
            Err(resp) => return resp,
        };
        let Some(rest) = line.strip_prefix("want ") else {
            if let Err(resp) = args.parse_line(line) {
                return resp;
            }
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(hex_oid) = parts.next() else {
            return bad_request("malformed want line");
        };
        match parse_oid(hex_oid) {
            Ok(oid) => args.wants.push(oid),
            Err(response) => return response,
        }
        if args.wants.len() > 1 {
            continue;
        }
        for cap in parts {
            match cap {
                "side-band-64k" => side_band_64k = true,
                "side-band" => side_band = true,
                "multi_ack_detailed" => multi_ack_detailed = true,
                "multi_ack" => multi_ack = true,
                "thin-pack" => args.thin_pack = true,
                "ofs-delta" => args.ofs_delta = true,
                "deepen-relative" => {
                    if let Err(resp) = args.parse_line(cap) {
                        return resp;
                    }
                }
                other if other.starts_with("object-format=") && other != "object-format=sha1" => {
                    return bad_request(format!("unsupported {other}"));
                }
                _ => {}
            }
        }
    }
    packets.next();

    if args.wants.is_empty() {
        // Client aborted before requesting any commits (valid in Smart HTTP v1).
        return upload_pack_response(Body::empty());
    }
    let has_negotiation = packets.peek().is_some();

    // Have lines and an optional `done`.
    for pkt in packets.filter(|pkt| **pkt != Pkt::Flush) {
        let line = match data_line(pkt, "have line") {
            Ok(line) => line,
            Err(resp) => return resp,
        };
        if line == "done" {
            args.done = true;
            break;
        }
        if let Some(hex_oid) = line.strip_prefix("have ") {
            match parse_oid(hex_oid) {
                Ok(oid) => args.haves.push(oid),
                Err(response) => return response,
            }
        }
    }

    let negotiation = match negotiate_for(state, caller, &project, &args).await {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let framing = if side_band_64k {
        PackFraming::SideBand64k
    } else if side_band {
        PackFraming::SideBand1k
    } else {
        PackFraming::Raw
    };

    let mut out = Vec::new();
    if args.depth.is_some() {
        // Each response to a deepening client starts with the shallow update.
        negotiation.write_shallow_update(&mut out);
        pkt_line::push_flush(&mut out);
        // A stateless client sends its wants alone first and reads only this.
        if !has_negotiation {
            return upload_pack_response(Body::from(out));
        }
    }

    if !args.done {
        if multi_ack_detailed {
            for oid in &negotiation.common_haves {
                pkt_line::push_fmt(&mut out, format_args!("ACK {} common\n", hex::encode(oid)));
            }
            if negotiation.ready
                && let Some(last) = negotiation.common_haves.last()
            {
                pkt_line::push_fmt(&mut out, format_args!("ACK {} ready\n", hex::encode(last)));
            }
            pkt_line::push_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        }
        if multi_ack {
            for oid in &negotiation.common_haves {
                pkt_line::push_fmt(
                    &mut out,
                    format_args!("ACK {} continue\n", hex::encode(oid)),
                );
            }
            pkt_line::push_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        }
        // Plain v1 (no multi_ack): NAK ends this round; a common ACK sends the pack right away.
        let Some(first_common) = negotiation.common_haves.first() else {
            pkt_line::push_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        };
        pkt_line::push_fmt(
            &mut out,
            format_args!("ACK {}\n", hex::encode(first_common)),
        );
        return send_pack(project, &args, negotiation, out, framing).await;
    }

    match negotiation.common_haves.first() {
        Some(first_common) => {
            pkt_line::push_fmt(
                &mut out,
                format_args!("ACK {}\n", hex::encode(first_common)),
            );
        }
        None => pkt_line::push_line(&mut out, b"NAK\n"),
    }
    send_pack(project, &args, negotiation, out, framing).await
}

/// Commits visited at most when testing whether negotiation can stop.
const READY_BUDGET: usize = 100_000;

struct Negotiation {
    /// The client's haves that the server has, in request order.
    common_haves: Vec<Bytes>,
    /// The commits to send, parents first.
    missing_commits: Vec<Bytes>,
    /// Commits to send that the client will have without their parents.
    cut: HashSet<Bytes>,
    /// New shallow commits of the client.
    new_shallow: Vec<Bytes>,
    /// Shallow commits of the client whose parents are now sent.
    unshallow: Vec<Bytes>,
    /// Every want has a common commit in its history, so negotiation can
    /// stop (Git's `ready`).
    ready: bool,
}

impl Negotiation {
    fn write_shallow_update(&self, out: &mut Vec<u8>) {
        for oid in &self.new_shallow {
            pkt_line::push_fmt(out, format_args!("shallow {}\n", hex::encode(oid)));
        }
        for oid in &self.unshallow {
            pkt_line::push_fmt(out, format_args!("unshallow {}\n", hex::encode(oid)));
        }
    }
}

/// [`negotiate`] for `caller`. A visitor who wants a commit that isn't public gets the refusal of
/// one that doesn't exist. What they claim to have is no secret to them.
async fn negotiate_for(
    state: &AppState,
    caller: Option<&UserId>,
    project: &Project,
    args: &FetchArgs,
) -> Result<Negotiation, Response> {
    if caller.is_none() {
        let wants = args.wants.iter().map(|id| &id[..]);
        let hidden = visitors::first_hidden(state, project, wants).await;
        if let Some(id) = hidden.map_err(map_api_error)? {
            return Err(unknown_want(id));
        }
    }
    negotiate(project, args)
}

/// Resolves a fetch against the project's in-memory `CommitGraph`, with
/// Git's shallow semantics: the client's shallow commits and the boundary of
/// `deepen` count as having no parents, and a client shallow commit that the
/// new depth reaches past is *unshallowed* by sending its parents.
fn negotiate(project: &Project, args: &FetchArgs) -> Result<Negotiation, Response> {
    project.with_graph(|graph| {
        let mut want_nodes = Vec::with_capacity(args.wants.len());
        for id in &args.wants {
            let Some(node) = graph.lookup(id) else {
                return Err(unknown_want(id));
            };
            want_nodes.push(node);
        }

        let mut have_nodes = HashSet::new();
        let mut common_haves = Vec::new();
        for id in &args.haves {
            if let Some(node) = graph.lookup(id)
                && have_nodes.insert(node)
            {
                common_haves.push(id.clone());
            }
        }

        // Unknown shallow commits are ignored, like Git does.
        let client_shallow: Vec<_> = args
            .shallow
            .iter()
            .filter_map(|id| graph.lookup(id))
            .collect();
        let mut cut: HashSet<_> = client_shallow.iter().copied().collect();
        let mut new_shallow = Vec::new();
        let mut unshallow = Vec::new();
        let mut send_from = want_nodes.clone();
        if let Some(depth) = args.depth {
            let (boundary, inside) = graph.deepen(&want_nodes, depth);
            for node in boundary {
                if cut.insert(node) {
                    new_shallow.push(graph.id(node).clone());
                }
            }
            for &node in &client_shallow {
                if inside.contains(&node) {
                    unshallow.push(graph.id(node).clone());
                    send_from.extend(graph.parents(node));
                }
            }
        }

        let haves: Vec<_> = have_nodes.iter().copied().collect();
        let missing = graph.missing_shallow(&send_from, &haves, &cut);
        let ready = graph.all_reach(&want_nodes, &have_nodes, READY_BUDGET);
        Ok(Negotiation {
            common_haves,
            cut: missing
                .iter()
                .filter(|node| cut.contains(node))
                .map(|&node| graph.id(node).clone())
                .collect(),
            missing_commits: missing
                .into_iter()
                .map(|node| graph.id(node).clone())
                .collect(),
            new_shallow,
            unshallow,
            ready,
        })
    })
}

/// Plans the pack and sends it after `prefix`. A full clone by a client that
/// takes `OFS_DELTA` entries is served from the Git clone snapshot of the
/// view, like Shelter's own clones.
async fn send_pack(
    project: Arc<Project>,
    args: &FetchArgs,
    negotiation: Negotiation,
    prefix: Vec<u8>,
    framing: PackFraming,
) -> Response {
    let options = PackOptions {
        ofs_delta: args.ofs_delta,
        thin: args.thin_pack,
    };
    let pack = match full_clone_view(&project, args) {
        Some(view_key) => full_clone_pack(&project, &view_key, &negotiation, options).await,
        None => fresh_pack(&project, &negotiation, options)
            .await
            .map(|rx| ReceiverStream::new(rx).boxed()),
    };
    match pack {
        Ok(pack) => pack_response(prefix, pack, framing),
        Err(err) => map_api_error(err),
    }
}

/// The key of the current view if `args` asks for all of it from scratch,
/// with a pack the clone cache can hold.
fn full_clone_view(project: &Project, args: &FetchArgs) -> Option<String> {
    if !args.haves.is_empty()
        || !args.shallow.is_empty()
        || args.depth.is_some()
        || !args.ofs_delta
        || project.limits().clone_cache_max == 0
    {
        return None;
    }
    // The wants and the key must come from the same view, so a snapshot
    // never answers for a view it doesn't contain.
    let view = project.current_view();
    let refs = collect_refs(project, &view);
    let tips: HashSet<&Bytes> = refs.refs.iter().map(|(_, oid)| oid).collect();
    let wants: HashSet<&Bytes> = args.wants.iter().collect();
    (wants == tips).then(|| view_key(&view))
}

type PackStream = BoxStream<'static, PackChunk>;

async fn fresh_pack(
    project: &Arc<Project>,
    negotiation: &Negotiation,
    options: PackOptions,
) -> ApiResult<mpsc::Receiver<PackChunk>> {
    let objects = plan_git_objects(project, negotiation).await?;
    Ok(git_pack::spawn_pack(project.clone(), objects, options))
}

/// The pack of a full clone of the view `view_key`: its stored snapshot, or
/// a new one.
async fn full_clone_pack(
    project: &Arc<Project>,
    view_key: &str,
    negotiation: &Negotiation,
    options: PackOptions,
) -> ApiResult<PackStream> {
    let snapshot = clone_snapshot(project, CloneKind::Git, view_key, async || {
        fresh_pack(project, negotiation, options).await
    })
    .await?;
    match snapshot {
        CloneSnapshot::Stored(hash) => match project.storage.read_clone(project.id, &hash).await? {
            Some(snapshot) => Ok(snapshot
                .into_body()
                .into_data_stream()
                .map(|chunk| chunk.map_err(ApiError::internal))
                .boxed()),
            // Released since the lookup.
            None => {
                Ok(ReceiverStream::new(fresh_pack(project, negotiation, options).await?).boxed())
            }
        },
        CloneSnapshot::Built { body, .. } => {
            Ok(futures::stream::once(async move { Ok(body) }).boxed())
        }
        CloneSnapshot::Streamed(pack) => Ok(pack),
    }
}

/// [`ProjectSource`] that shows the commits in `cut` without parents, so the
/// planner sends their whole trees to a shallow client.
struct ShallowSource<'a> {
    inner: ProjectSource<'a>,
    cut: &'a HashSet<Bytes>,
}

#[async_trait]
impl ObjectSource for ShallowSource<'_> {
    async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError> {
        let commit = self.inner.commit(id).await?;
        if !self.cut.contains(id) {
            return Ok(commit);
        }
        Ok(Arc::new(pb::Commit {
            parents: Vec::new(),
            ..(*commit).clone()
        }))
    }

    async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
        self.inner.tree(id).await
    }
}

/// Plans every Git object of the negotiated commits, deduplicated by Git
/// object identity, with the planner's delta bases.
///
/// Unlike Shelter's native protocol:
/// 1. Git does not treat the empty tree (`4b825dc6…`) as implicit, so we include it whenever
///    any planned commit references it in its `root_tree` or `extra_trees`.
/// 2. Shelter distinguishes `ObjectKind::File` and `ObjectKind::Symlink`, whereas both are
///    `OBJ_BLOB` in Git. Deduplicating by `(git_type, id)` prevents duplicate-object errors in
///    `git index-pack` when a regular file and a symlink share the same byte content.
async fn plan_git_objects(
    project: &Project,
    negotiation: &Negotiation,
) -> ApiResult<Vec<GitObject>> {
    let missing_commits = &negotiation.missing_commits;
    if missing_commits.is_empty() {
        return Ok(Vec::new());
    }

    let empty_tree_id = project.empty_tree_id();
    let need_empty_tree = project.with_graph(|graph| {
        missing_commits.iter().any(|id| {
            graph.commit(id).is_some_and(|commit| {
                commit.root_tree.contains(&empty_tree_id)
                    || commit.extra_trees.contains(&empty_tree_id)
            })
        })
    });

    let source = ShallowSource {
        inner: ProjectSource {
            project,
            overlay: None,
        },
        cut: &negotiation.cut,
    };
    let mut planner = Planner::new(&source, project.root_commit_id(), empty_tree_id.clone());
    for id in missing_commits {
        planner.add_commit(id).await?;
    }

    let items = planner.into_items();
    let mut seen: HashSet<(u8, Bytes)> = HashSet::with_capacity(items.len() + 1);
    let mut objects = Vec::with_capacity(items.len() + 1);
    if need_empty_tree {
        seen.insert((git_pack::OBJ_TREE, empty_tree_id.clone()));
        objects.push(GitObject {
            kind: ObjectKind::Tree,
            id: empty_tree_id,
            base: None,
        });
    }
    for item in items {
        if seen.insert((git_type(item.kind), item.id.clone())) {
            objects.push(GitObject {
                kind: item.kind,
                id: item.id,
                base: item.base,
            });
        }
    }
    Ok(objects)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PackFraming {
    Raw,
    SideBand1k,
    SideBand64k,
}

impl PackFraming {
    /// The largest side-band payload, or `None` for a raw pack.
    fn sideband_max(self) -> Option<usize> {
        match self {
            Self::Raw => None,
            Self::SideBand1k => Some(SIDEBAND_1K_MAX),
            Self::SideBand64k => Some(SIDEBAND_64K_MAX),
        }
    }
}

/// Streams `prefix`, then `pack` in `framing`. A failure mid-pack is sent on
/// the side-band error channel, or aborts a raw body.
fn pack_response(prefix: Vec<u8>, mut pack: PackStream, framing: PackFraming) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    tokio::spawn(async move {
        if !prefix.is_empty() && tx.send(Ok(Bytes::from(prefix))).await.is_err() {
            return;
        }
        while let Some(chunk) = pack.next().await {
            let out = match chunk {
                Ok(bytes) => Ok(frame_pack_bytes(bytes, framing)),
                Err(err) => {
                    let _ = tx.send(pack_error(&err, framing)).await;
                    return;
                }
            };
            if tx.send(out).await.is_err() {
                return;
            }
        }
        if framing != PackFraming::Raw {
            let _ = tx.send(Ok(Bytes::from_static(b"0000"))).await;
        }
    });
    upload_pack_response(Body::from_stream(ReceiverStream::new(rx)))
}

fn pack_error(err: &ApiError, framing: PackFraming) -> Result<Bytes, std::io::Error> {
    if framing == PackFraming::Raw {
        return Err(std::io::Error::other(err.to_string()));
    }
    let mut out = Vec::new();
    let msg = format!("error: {}\n", err.message);
    pkt_line::push_sideband(&mut out, 3, msg.as_bytes(), SIDEBAND_1K_MAX);
    pkt_line::push_flush(&mut out);
    Ok(Bytes::from(out))
}

fn frame_pack_bytes(pack_bytes: Bytes, framing: PackFraming) -> Bytes {
    let Some(max) = framing.sideband_max() else {
        return pack_bytes;
    };
    let mut out = Vec::with_capacity(pack_bytes.len() + pack_bytes.len().div_ceil(max) * 5);
    pkt_line::push_sideband(&mut out, 1, &pack_bytes, max);
    Bytes::from(out)
}

/// Parses a SHA-1 object ID of a request line; a malformed one is a `400` response.
fn parse_oid(hex_oid: &str) -> Result<Bytes, Response> {
    git::decode_object_id(hex_oid.as_bytes(), 20)
        .ok_or_else(|| bad_request(format!("invalid object id {hex_oid:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_matching_and_isolation() {
        let empty = HeaderMap::new();
        let mut upload_ct = HeaderMap::new();
        upload_ct.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_UPLOAD_PACK_REQUEST),
        );
        let mut receive_ct = HeaderMap::new();
        receive_ct.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(CONTENT_TYPE_RECEIVE_PACK_REQUEST),
        );

        // .git paths always match
        assert_eq!(
            parse_route(
                &Method::GET,
                "/alice/demo.git/info/refs",
                Some("service=git-upload-pack"),
                &empty
            ),
            Some(GitRoute::InfoRefs {
                key: ProjectPath::parse("alice/demo").unwrap(),
                service: Some("git-upload-pack".into()),
            })
        );
        assert_eq!(
            parse_route(
                &Method::POST,
                "/alice/demo.git/git-upload-pack",
                None,
                &empty
            ),
            Some(GitRoute::UploadPack {
                key: ProjectPath::parse("alice/demo").unwrap(),
            })
        );
        assert_eq!(
            parse_route(
                &Method::POST,
                "/alice/demo.git/git-receive-pack",
                None,
                &empty
            ),
            Some(GitRoute::ReceivePack)
        );

        // Non-.git paths match via query / Content-Type
        assert_eq!(
            parse_route(
                &Method::GET,
                "/alice/demo/info/refs",
                Some("service=git-upload-pack"),
                &empty
            ),
            Some(GitRoute::InfoRefs {
                key: ProjectPath::parse("alice/demo").unwrap(),
                service: Some("git-upload-pack".into()),
            })
        );
        assert_eq!(
            parse_route(&Method::GET, "/alice/demo/info/refs", None, &empty),
            None
        );
        assert_eq!(
            parse_route(
                &Method::POST,
                "/alice/demo/git-upload-pack",
                None,
                &upload_ct
            ),
            Some(GitRoute::UploadPack {
                key: ProjectPath::parse("alice/demo").unwrap(),
            })
        );
        assert_eq!(
            parse_route(&Method::POST, "/alice/demo/git-upload-pack", None, &empty),
            None
        );
        assert_eq!(
            parse_route(
                &Method::POST,
                "/alice/demo/git-receive-pack",
                None,
                &receive_ct
            ),
            Some(GitRoute::ReceivePack)
        );

        // Reserved prefixes and invalid project paths are never intercepted
        for path in [
            "/api/v1/info/refs",
            "/api/v1/projects/alice/demo.git/info/refs",
            "/_treat/sync/info/refs",
            "/assets/app/info/refs",
            "/acme/tools/demo.git/info/refs",
            "/alice/demo.git.git/info/refs",
            "/alice%2Fdemo.git/info/refs",
            "/alice/demo%252Bwiki.git/info/refs",
            "/alice/demo%20wiki.git/info/refs",
        ] {
            assert_eq!(
                parse_route(&Method::GET, path, Some("service=git-upload-pack"), &empty),
                None,
                "{path} should not match"
            );
        }
    }
}
