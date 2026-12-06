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
//! - Every route needs an API token (HTTP Basic password or `Bearer`), else `401` with
//!   `WWW-Authenticate: Basic realm="Shelter"` ([`middleware`]).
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
use shelter_proto::ObjectKind;
use shelter_proto::ids::to_hex;
use shelter_proto::pb;
use shelter_proto::walk::ObjectSource;
use shelter_proto::walk::Planner;
use shelter_proto::walk::WalkError;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use treat::axum::body::Body;
use treat::axum::extract::Request;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::http::HeaderValue;
use treat::axum::http::Method;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::middleware::Next;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::auth;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch::view_key;
use crate::server::git_pack;
use crate::server::git_pack::GitObject;
use crate::server::git_pack::PackChunk;
use crate::server::git_pack::PackOptions;
use crate::server::git_pack::git_type;
use crate::server::project::Project;
use crate::server::project::ProjectSource;
use crate::server::project::Registry;
use crate::server::storage::CloneKind;
use crate::server::storage::ProjectPath;

const SERVICE_UPLOAD_PACK: &str = "git-upload-pack";
const SERVICE_RECEIVE_PACK: &str = "git-receive-pack";

const CONTENT_TYPE_UPLOAD_PACK_ADVERTISEMENT: &str = "application/x-git-upload-pack-advertisement";
const CONTENT_TYPE_UPLOAD_PACK_REQUEST: &str = "application/x-git-upload-pack-request";
const CONTENT_TYPE_UPLOAD_PACK_RESULT: &str = "application/x-git-upload-pack-result";
const CONTENT_TYPE_RECEIVE_PACK_REQUEST: &str = "application/x-git-receive-pack-request";

const AGENT: &str = concat!("shelter-server/", env!("CARGO_PKG_VERSION"));

/// Largest `git-upload-pack` request body accepted (raw or after gzip decompression).
const MAX_REQUEST_BYTES: usize = 64 << 20;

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

/// Axum middleware that intercepts read-only Git Smart HTTP requests and passes all other
/// requests unchanged to the Shelter API / Treat router.
///
/// Every Git request needs an API token, as HTTP Basic password (what `git` sends from a
/// credential helper or `https://user:token@host/…` URL; the user name is ignored) or as
/// `Authorization: Bearer`. Without valid credentials it gets `401` with
/// `WWW-Authenticate: Basic realm="Shelter"`, so `git` asks its credential helper.
pub async fn middleware(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let Some(route) = parse_route(
        request.method(),
        request.uri().path(),
        request.uri().query(),
        request.headers(),
    ) else {
        return next.run(request).await;
    };

    match auth::header_user(&state, request.headers()).await {
        Ok(Some(_user)) => {}
        Ok(None) => return unauthorized(),
        Err(err) => {
            tracing::error!("git-http authentication failed: {err}");
            return plain_error(StatusCode::INTERNAL_SERVER_ERROR, "authentication failed\n");
        }
    }

    let registry = &state.registry;
    match route {
        GitRoute::ReceivePack => receive_pack_forbidden(),
        GitRoute::InfoRefs { key, service } => {
            handle_info_refs(registry, &key, service.as_deref(), request.headers()).await
        }
        GitRoute::UploadPack { key } => {
            let (parts, body) = request.into_parts();
            handle_upload_pack(registry, &key, &parts.headers, body).await
        }
    }
}

/// The `401` of a Git request without valid credentials.
fn unauthorized() -> Response {
    let mut response = plain_error(
        StatusCode::UNAUTHORIZED,
        "authentication required: use an API token as the password\n",
    );
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"Shelter\""),
    );
    response
}

/// Returns `true` for reserved server path prefixes that must never be treated as project paths.
fn is_reserved_prefix(path: &str) -> bool {
    matches!(path, "/api" | "/_treat" | "/assets")
        || path.starts_with("/api/")
        || path.starts_with("/_treat/")
        || path.starts_with("/assets/")
}

/// Strips an optional `.git` suffix and validates the remaining project path.
fn extract_project_path(repo_path: &str) -> Option<(ProjectPath, bool)> {
    let (raw, had_git_suffix) = match repo_path.strip_suffix(".git") {
        Some(stripped) => (stripped, true),
        None => (repo_path, false),
    };
    let key = ProjectPath::parse(raw)?;
    Some((key, had_git_suffix))
}

/// Extracts the first `service=...` parameter from a raw query string.
fn query_service(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "service").then(|| v.to_owned())
    })
}

fn header_content_type<'a>(headers: &'a HeaderMap) -> Option<&'a str> {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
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
    if method == Method::POST {
        if let Some(repo_path) = trimmed.strip_suffix("/git-upload-pack") {
            let (key, had_git_suffix) = extract_project_path(repo_path)?;
            let is_git_ct = header_content_type(headers)
                .is_some_and(|ct| ct.starts_with(CONTENT_TYPE_UPLOAD_PACK_REQUEST));
            if !had_git_suffix && !is_git_ct {
                return None;
            }
            return Some(GitRoute::UploadPack { key });
        }
        if let Some(repo_path) = trimmed.strip_suffix("/git-receive-pack") {
            let (_key, had_git_suffix) = extract_project_path(repo_path)?;
            let is_git_ct = header_content_type(headers)
                .is_some_and(|ct| ct.starts_with(CONTENT_TYPE_RECEIVE_PACK_REQUEST));
            if !had_git_suffix && !is_git_ct {
                return None;
            }
            return Some(GitRoute::ReceivePack);
        }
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

fn plain_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        message.into(),
    )
        .into_response()
}

fn receive_pack_forbidden() -> Response {
    plain_error(
        StatusCode::FORBIDDEN,
        "git-receive-pack is not supported; Shelter Git HTTP is read-only (use `shl push`)\n",
    )
}

fn map_api_error(err: ApiError) -> Response {
    if err.status.is_server_error() {
        tracing::error!(code = err.code, "git-http error: {}", err.message);
    }
    if err.code == "project_not_found" {
        return plain_error(StatusCode::NOT_FOUND, "repository not found\n");
    }
    plain_error(err.status, format!("{}\n", err.message))
}

async fn load_git_project(
    registry: &Registry,
    key: &ProjectPath,
) -> Result<Arc<Project>, Response> {
    let project = registry.get(key).await.map_err(map_api_error)?;
    project.refresh().await.map_err(map_api_error)?;
    let format = project.format();
    if format.name != shelter_proto::git::FORMAT_NAME || format.object_id_length != 20 {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            format!(
                "project {key} uses unsupported object format {:?} ({}-byte ids)\n",
                format.name, format.object_id_length
            ),
        ));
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

/// The Git refs of `view`.
fn collect_refs(project: &Project, view: &pb::View) -> ProjectRefs {
    let default_bookmark = &project.config.default_bookmark;
    let head_symref = format!("refs/heads/{default_bookmark}");
    let mut head_oid = None;
    let mut refs = Vec::with_capacity(view.bookmarks.len() + view.tags.len());

    for r in &view.bookmarks {
        if let Some(id) = r.target.as_ref().and_then(|t| t.as_normal()) {
            if r.name == *default_bookmark {
                head_oid = Some(id.clone());
            }
            refs.push((format!("refs/heads/{}", r.name), id.clone()));
        }
    }
    for r in &view.tags {
        if let Some(id) = r.target.as_ref().and_then(|t| t.as_normal()) {
            refs.push((format!("refs/tags/{}", r.name), id.clone()));
        }
    }
    refs.sort_by(|a, b| a.0.cmp(&b.0));

    ProjectRefs {
        head_symref,
        head_oid,
        refs,
    }
}

/// `GET /{path}[.git]/info/refs?service=git-upload-pack`.
async fn handle_info_refs(
    registry: &Registry,
    key: &ProjectPath,
    service: Option<&str>,
    headers: &HeaderMap,
) -> Response {
    match service {
        Some(SERVICE_UPLOAD_PACK) => {}
        Some(SERVICE_RECEIVE_PACK) => return receive_pack_forbidden(),
        Some(other) => {
            return plain_error(
                StatusCode::FORBIDDEN,
                format!("unsupported git service {other:?}\n"),
            );
        }
        None => {
            return plain_error(
                StatusCode::FORBIDDEN,
                "dumb HTTP protocol is not supported; use Smart HTTP (?service=git-upload-pack)\n",
            );
        }
    }

    let project = match load_git_project(registry, key).await {
        Ok(project) => project,
        Err(resp) => return resp,
    };

    let mut out = Vec::new();
    push_pkt_line(&mut out, b"# service=git-upload-pack\n");
    push_flush(&mut out);

    if wants_protocol_v2(headers) {
        push_pkt_line(&mut out, b"version 2\n");
        push_pkt_line(&mut out, format!("agent={AGENT}\n").as_bytes());
        push_pkt_line(&mut out, b"ls-refs=unborn\n");
        push_pkt_line(&mut out, b"fetch=shallow wait-for-done\n");
        push_pkt_line(&mut out, b"object-format=sha1\n");
        push_flush(&mut out);
    } else {
        let project_refs = collect_refs(&project, &project.current_view());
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

        let mut all_refs: Vec<(&str, &Bytes)> = Vec::with_capacity(project_refs.refs.len() + 1);
        if let Some(head) = &project_refs.head_oid {
            all_refs.push(("HEAD", head));
        }
        for (name, oid) in &project_refs.refs {
            all_refs.push((name.as_str(), oid));
        }

        if all_refs.is_empty() {
            let line = format!("{} capabilities^{{}}\0{caps}\n", "0".repeat(40));
            push_pkt_line(&mut out, line.as_bytes());
        } else {
            let (first_name, first_oid) = all_refs[0];
            let first_line = format!("{} {first_name}\0{caps}\n", hex::encode(first_oid));
            push_pkt_line(&mut out, first_line.as_bytes());
            for &(name, oid) in &all_refs[1..] {
                let line = format!("{} {name}\n", hex::encode(oid));
                push_pkt_line(&mut out, line.as_bytes());
            }
        }
        push_flush(&mut out);
    }

    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(CONTENT_TYPE_UPLOAD_PACK_ADVERTISEMENT),
            ),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        out,
    )
        .into_response()
}

/// `POST /{path}[.git]/git-upload-pack`.
async fn handle_upload_pack(
    registry: &Registry,
    key: &ProjectPath,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let project = match load_git_project(registry, key).await {
        Ok(project) => project,
        Err(resp) => return resp,
    };

    let raw_body = match read_upload_pack_body(headers, body).await {
        Ok(bytes) => bytes,
        Err(resp) => return resp,
    };

    let packets = match parse_pkt_lines(&raw_body) {
        Ok(packets) => packets,
        Err(err) => return plain_error(StatusCode::BAD_REQUEST, format!("{err}\n")),
    };

    if wants_protocol_v2(headers) {
        handle_v2_command(project, &packets).await
    } else {
        handle_v1_upload_pack(project, &packets).await
    }
}

async fn read_upload_pack_body(headers: &HeaderMap, body: Body) -> Result<Bytes, Response> {
    let bytes = treat::axum::body::to_bytes(body, MAX_REQUEST_BYTES)
        .await
        .map_err(|err| {
            let inner = err.into_inner();
            if inner.is::<http_body_util::LengthLimitError>() {
                plain_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "git-upload-pack request body is too large\n",
                )
            } else {
                plain_error(
                    StatusCode::BAD_REQUEST,
                    format!("failed to read git-upload-pack request body: {inner}\n"),
                )
            }
        })?;

    let is_gzip = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            let v = v.trim();
            v.eq_ignore_ascii_case("gzip") || v.eq_ignore_ascii_case("x-gzip")
        });
    if !is_gzip {
        return Ok(bytes);
    }
    gunzip(&bytes, MAX_REQUEST_BYTES)
        .map(Bytes::from)
        .map_err(|err| {
            plain_error(
                StatusCode::BAD_REQUEST,
                format!("invalid gzip body: {err}\n"),
            )
        })
}

/// Decompresses a gzip-encoded request body up to `max_bytes`.
fn gunzip(input: &[u8], max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut inflate = zlib_rs::Inflate::new(true, 16 + 15);
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    let mut in_pos = 0usize;
    loop {
        let before_in = inflate.total_in();
        let before_out = inflate.total_out();
        let status = inflate
            .decompress(&input[in_pos..], &mut chunk, zlib_rs::InflateFlush::NoFlush)
            .map_err(|err| err.as_str().to_owned())?;
        let consumed = (inflate.total_in() - before_in) as usize;
        let produced = (inflate.total_out() - before_out) as usize;
        in_pos += consumed;
        if out.len().saturating_add(produced) > max_bytes {
            return Err("decompressed request body exceeds size limit".to_owned());
        }
        out.extend_from_slice(&chunk[..produced]);
        match status {
            zlib_rs::Status::StreamEnd => return Ok(out),
            zlib_rs::Status::Ok | zlib_rs::Status::BufError => {
                if consumed == 0 && produced == 0 {
                    return Err("truncated gzip stream".to_owned());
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
            (header::CACHE_CONTROL, HeaderValue::from_static("no-cache")),
        ],
        body,
    )
        .into_response()
}

/// A refusal the user should see: an `ERR` packet, which Git prints as
/// `remote error: <message>` (an HTTP error status only shows the status).
fn err_response(message: impl std::fmt::Display) -> Response {
    let mut out = Vec::new();
    push_pkt_line(&mut out, format!("ERR {message}\n").as_bytes());
    upload_pack_response(Body::from(out))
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
        let oid = |hex| {
            decode_sha1_hex(hex)
                .map_err(|err| plain_error(StatusCode::BAD_REQUEST, format!("{err}\n")))
        };
        if let Some(hex) = line.strip_prefix("have ") {
            self.haves.push(oid(hex)?);
        } else if let Some(hex) = line.strip_prefix("shallow ") {
            self.shallow.push(oid(hex)?);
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
async fn handle_v2_command(project: Arc<Project>, packets: &[Pkt<'_>]) -> Response {
    let mut command: Option<&str> = None;
    let mut idx = 0;

    // Header section: command and capabilities until Delim or Flush.
    while idx < packets.len() {
        match packets[idx] {
            Pkt::Delim => {
                idx += 1;
                break;
            }
            Pkt::Flush => {
                idx += 1;
                break;
            }
            Pkt::ResponseEnd => {
                return plain_error(
                    StatusCode::BAD_REQUEST,
                    "unexpected response-end packet in v2 request\n",
                );
            }
            Pkt::Data(data) => {
                let Ok(line) = std::str::from_utf8(strip_lf(data)) else {
                    return plain_error(StatusCode::BAD_REQUEST, "non-UTF-8 v2 header line\n");
                };
                if let Some(cmd) = line.strip_prefix("command=") {
                    command = Some(cmd);
                } else if let Some(fmt) = line.strip_prefix("object-format=")
                    && fmt != "sha1"
                {
                    return plain_error(
                        StatusCode::BAD_REQUEST,
                        format!("unsupported object-format {fmt:?}\n"),
                    );
                }
                idx += 1;
            }
        }
    }

    // Argument section: lines until Flush.
    let mut args = Vec::new();
    while idx < packets.len() {
        match packets[idx] {
            Pkt::Flush => break,
            Pkt::Data(data) => {
                let Ok(line) = std::str::from_utf8(strip_lf(data)) else {
                    return plain_error(StatusCode::BAD_REQUEST, "non-UTF-8 v2 argument line\n");
                };
                args.push(line);
                idx += 1;
            }
            Pkt::Delim | Pkt::ResponseEnd => {
                return plain_error(
                    StatusCode::BAD_REQUEST,
                    "unexpected control packet in v2 arguments\n",
                );
            }
        }
    }

    match command {
        Some("ls-refs") => handle_v2_ls_refs(&project, &args),
        Some("fetch") => handle_v2_fetch(project, &args).await,
        Some(other) => plain_error(
            StatusCode::BAD_REQUEST,
            format!("unsupported protocol v2 command {other:?}\n"),
        ),
        None => plain_error(StatusCode::BAD_REQUEST, "missing protocol v2 command\n"),
    }
}

fn handle_v2_ls_refs(project: &Project, args: &[&str]) -> Response {
    let mut symrefs = false;
    let mut unborn = false;
    let mut prefixes: Vec<&str> = Vec::new();
    for &arg in args {
        if arg == "symrefs" {
            symrefs = true;
        } else if arg == "unborn" {
            unborn = true;
        } else if arg == "peel" {
            // Shelter tags point directly to commits (lightweight tags); nothing to peel.
        } else if let Some(prefix) = arg.strip_prefix("ref-prefix ") {
            prefixes.push(prefix);
        }
    }

    let matches_prefix = |name: &str| -> bool {
        prefixes.is_empty() || prefixes.iter().any(|prefix| name.starts_with(prefix))
    };

    let project_refs = collect_refs(project, &project.current_view());
    let mut out = Vec::new();

    if matches_prefix("HEAD") {
        if let Some(oid) = &project_refs.head_oid {
            let mut line = format!("{} HEAD", hex::encode(oid));
            if symrefs {
                line.push_str(" symref-target:");
                line.push_str(&project_refs.head_symref);
            }
            line.push('\n');
            push_pkt_line(&mut out, line.as_bytes());
        } else if unborn {
            let mut line = String::from("unborn HEAD");
            if symrefs {
                line.push_str(" symref-target:");
                line.push_str(&project_refs.head_symref);
            }
            line.push('\n');
            push_pkt_line(&mut out, line.as_bytes());
        }
    }

    for (name, oid) in &project_refs.refs {
        if matches_prefix(name) {
            let line = format!("{} {name}\n", hex::encode(oid));
            push_pkt_line(&mut out, line.as_bytes());
        }
    }
    push_flush(&mut out);

    upload_pack_response(Body::from(out))
}

async fn handle_v2_fetch(project: Arc<Project>, lines: &[&str]) -> Response {
    let mut args = FetchArgs::default();
    let mut wait_for_done = false;
    for &line in lines {
        if let Some(hex_oid) = line.strip_prefix("want ") {
            match decode_sha1_hex(hex_oid) {
                Ok(oid) => args.wants.push(oid),
                Err(err) => return plain_error(StatusCode::BAD_REQUEST, format!("{err}\n")),
            }
        } else if line == "thin-pack" {
            args.thin_pack = true;
        } else if line == "ofs-delta" {
            args.ofs_delta = true;
        } else if line == "wait-for-done" {
            wait_for_done = true;
        } else if let Err(resp) = args.parse_line(line) {
            // `no-progress`, `include-tag` (tags are lightweight) and
            // unknown lines are ignored.
            return resp;
        }
    }

    let negotiation = match negotiate(&project, &args) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let mut out = Vec::new();
    if !args.done {
        push_pkt_line(&mut out, b"acknowledgments\n");
        if negotiation.common_haves.is_empty() {
            push_pkt_line(&mut out, b"NAK\n");
        } else {
            for oid in &negotiation.common_haves {
                push_pkt_line(&mut out, format!("ACK {}\n", hex::encode(oid)).as_bytes());
            }
        }
        if !negotiation.ready || wait_for_done {
            push_flush(&mut out);
            return upload_pack_response(Body::from(out));
        }
        // Enough is known in common: send the pack without waiting for `done`.
        push_pkt_line(&mut out, b"ready\n");
        push_delim(&mut out);
    }
    if args.depth.is_some() || !args.shallow.is_empty() {
        push_pkt_line(&mut out, b"shallow-info\n");
        negotiation.write_shallow_update(&mut out);
        push_delim(&mut out);
    }
    push_pkt_line(&mut out, b"packfile\n");
    send_pack(project, &args, negotiation, out, PackFraming::SideBand64k).await
}

/// Handles a Protocol v1 `POST .../git-upload-pack` request.
async fn handle_v1_upload_pack(project: Arc<Project>, packets: &[Pkt<'_>]) -> Response {
    let mut args = FetchArgs::default();
    let mut side_band_64k = false;
    let mut side_band = false;
    let mut multi_ack = false;
    let mut multi_ack_detailed = false;

    let mut idx = 0;
    // Phase 1: want lines (the first may carry client capabilities), then
    // `shallow` and `deepen` lines, up to a flush.
    while idx < packets.len() {
        match packets[idx] {
            Pkt::Flush => {
                idx += 1;
                break;
            }
            Pkt::Data(data) => {
                let Ok(line) = std::str::from_utf8(strip_lf(data)) else {
                    return plain_error(StatusCode::BAD_REQUEST, "non-UTF-8 want line\n");
                };
                if let Some(rest) = line.strip_prefix("want ") {
                    let mut parts = rest.split_whitespace();
                    let Some(hex_oid) = parts.next() else {
                        return plain_error(StatusCode::BAD_REQUEST, "malformed want line\n");
                    };
                    match decode_sha1_hex(hex_oid) {
                        Ok(oid) => args.wants.push(oid),
                        Err(err) => {
                            return plain_error(StatusCode::BAD_REQUEST, format!("{err}\n"));
                        }
                    }
                    if args.wants.len() == 1 {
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
                                other if other.starts_with("object-format=") => {
                                    if other != "object-format=sha1" {
                                        return plain_error(
                                            StatusCode::BAD_REQUEST,
                                            format!("unsupported {other}\n"),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                } else if let Err(resp) = args.parse_line(line) {
                    return resp;
                }
                idx += 1;
            }
            Pkt::Delim | Pkt::ResponseEnd => {
                return plain_error(
                    StatusCode::BAD_REQUEST,
                    "unexpected v2 control packet in v1 request\n",
                );
            }
        }
    }

    if args.wants.is_empty() {
        // Client aborted before requesting any commits (valid in Smart HTTP v1).
        return upload_pack_response(Body::empty());
    }
    let has_negotiation = idx < packets.len();

    // Phase 2: have lines and optional `done`.
    while idx < packets.len() {
        match packets[idx] {
            Pkt::Flush => {
                idx += 1;
            }
            Pkt::Data(data) => {
                let Ok(line) = std::str::from_utf8(strip_lf(data)) else {
                    return plain_error(StatusCode::BAD_REQUEST, "non-UTF-8 have line\n");
                };
                if line == "done" {
                    args.done = true;
                    break;
                }
                if let Some(hex_oid) = line.strip_prefix("have ") {
                    match decode_sha1_hex(hex_oid) {
                        Ok(oid) => args.haves.push(oid),
                        Err(err) => {
                            return plain_error(StatusCode::BAD_REQUEST, format!("{err}\n"));
                        }
                    }
                }
                idx += 1;
            }
            Pkt::Delim | Pkt::ResponseEnd => {
                return plain_error(
                    StatusCode::BAD_REQUEST,
                    "unexpected v2 control packet in v1 request\n",
                );
            }
        }
    }

    let negotiation = match negotiate(&project, &args) {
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
        push_flush(&mut out);
        // A stateless client sends its wants alone first and reads only this.
        if !has_negotiation {
            return upload_pack_response(Body::from(out));
        }
    }

    if !args.done {
        if multi_ack_detailed {
            for oid in &negotiation.common_haves {
                push_pkt_line(
                    &mut out,
                    format!("ACK {} common\n", hex::encode(oid)).as_bytes(),
                );
            }
            if negotiation.ready
                && let Some(last) = negotiation.common_haves.last()
            {
                push_pkt_line(
                    &mut out,
                    format!("ACK {} ready\n", hex::encode(last)).as_bytes(),
                );
            }
            push_pkt_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        }
        if multi_ack {
            for oid in &negotiation.common_haves {
                push_pkt_line(
                    &mut out,
                    format!("ACK {} continue\n", hex::encode(oid)).as_bytes(),
                );
            }
            push_pkt_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        }
        // Plain v1 (no multi_ack): NAK ends this round; a common ACK sends the pack right away.
        let Some(first_common) = negotiation.common_haves.first() else {
            push_pkt_line(&mut out, b"NAK\n");
            return upload_pack_response(Body::from(out));
        };
        push_pkt_line(
            &mut out,
            format!("ACK {}\n", hex::encode(first_common)).as_bytes(),
        );
        return send_pack(project, &args, negotiation, out, framing).await;
    }

    if let Some(first_common) = negotiation.common_haves.first() {
        push_pkt_line(
            &mut out,
            format!("ACK {}\n", hex::encode(first_common)).as_bytes(),
        );
    } else {
        push_pkt_line(&mut out, b"NAK\n");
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
            push_pkt_line(out, format!("shallow {}\n", hex::encode(oid)).as_bytes());
        }
        for oid in &self.unshallow {
            push_pkt_line(out, format!("unshallow {}\n", hex::encode(oid)).as_bytes());
        }
    }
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
                return Err(err_response(format!(
                    "upload-pack: not our ref {}; the project changed since its refs were \
                     listed, run the command again",
                    to_hex(id)
                )));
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
        Some(view_key) => full_clone_pack(&project, view_key, &negotiation, options).await,
        None => plan_git_objects(&project, &negotiation)
            .await
            .map(|objects| {
                ReceiverStream::new(git_pack::spawn_pack(project.clone(), objects, options)).boxed()
            }),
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

/// The pack of a full clone of the view `view_key`: its stored snapshot, or
/// a new one. Only one task builds a snapshot at a time; packs larger than
/// the cache limit are streamed instead.
async fn full_clone_pack(
    project: &Arc<Project>,
    view_key: String,
    negotiation: &Negotiation,
    options: PackOptions,
) -> ApiResult<PackStream> {
    if let Some(pack) = stored_clone_pack(project, &view_key).await? {
        return Ok(pack);
    }
    let _guard = project.clone_lock.lock().await;
    if let Some(pack) = stored_clone_pack(project, &view_key).await? {
        return Ok(pack);
    }
    let objects = plan_git_objects(project, negotiation).await?;
    let mut rx = git_pack::spawn_pack(project.clone(), objects, options);
    let limit = project.limits().clone_cache_max;
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut size = 0u64;
    while let Some(chunk) = rx.recv().await {
        let chunk = chunk?;
        size += chunk.len() as u64;
        chunks.push(chunk);
        if size > limit {
            let head = futures::stream::iter(chunks.into_iter().map(Ok));
            return Ok(head.chain(ReceiverStream::new(rx)).boxed());
        }
    }
    let pack = Bytes::from(chunks.concat());
    let hash = project
        .storage
        .put_clone(project.id, CloneKind::Git, &view_key, pack.clone())
        .await?;
    tracing::info!(project = %project.key, clone = %hash, "cached git clone");
    Ok(futures::stream::once(async move { Ok(pack) }).boxed())
}

async fn stored_clone_pack(project: &Project, view_key: &str) -> ApiResult<Option<PackStream>> {
    let storage = &project.storage;
    let Some(hash) = storage
        .clone_for_view(project.id, CloneKind::Git, view_key)
        .await?
    else {
        return Ok(None);
    };
    // `None` if the snapshot was released since.
    let Some(snapshot) = storage.read_clone(project.id, &hash).await? else {
        return Ok(None);
    };
    Ok(Some(
        snapshot
            .into_body()
            .into_data_stream()
            .map(|chunk| chunk.map_err(ApiError::internal))
            .boxed(),
    ))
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

    async fn tree(&self, path: &str, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
        self.inner.tree(path, id).await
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
                Ok(bytes) => Ok(Bytes::from(frame_pack_bytes(&bytes, framing))),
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
    match framing {
        PackFraming::SideBand64k | PackFraming::SideBand1k => {
            let mut out = Vec::new();
            let msg = format!("error: {}\n", err.message);
            push_sideband(&mut out, 3, msg.as_bytes(), SIDEBAND_1K_MAX);
            push_flush(&mut out);
            Ok(Bytes::from(out))
        }
        PackFraming::Raw => Err(std::io::Error::other(err.to_string())),
    }
}

fn frame_pack_bytes(pack_bytes: &[u8], framing: PackFraming) -> Vec<u8> {
    match framing {
        PackFraming::Raw => pack_bytes.to_vec(),
        PackFraming::SideBand64k => {
            let mut out = Vec::with_capacity(pack_bytes.len() + 64);
            push_sideband(&mut out, 1, pack_bytes, SIDEBAND_64K_MAX);
            out
        }
        PackFraming::SideBand1k => {
            let mut out = Vec::with_capacity(pack_bytes.len() + (pack_bytes.len() / 995 + 1) * 5);
            push_sideband(&mut out, 1, pack_bytes, SIDEBAND_1K_MAX);
            out
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Pkt<'a> {
    Flush,
    Delim,
    ResponseEnd,
    Data(&'a [u8]),
}

fn parse_pkt_lines(mut input: &[u8]) -> Result<Vec<Pkt<'_>>, String> {
    let mut packets = Vec::new();
    while !input.is_empty() {
        if input.len() < 4 {
            return Err("truncated pkt-line length".to_owned());
        }
        let len_str = std::str::from_utf8(&input[..4])
            .map_err(|_| "invalid non-UTF-8 pkt-line length".to_owned())?;
        let len = usize::from_str_radix(len_str, 16)
            .map_err(|_| format!("invalid pkt-line length {len_str:?}"))?;
        input = &input[4..];
        match len {
            0 => packets.push(Pkt::Flush),
            1 => packets.push(Pkt::Delim),
            2 => packets.push(Pkt::ResponseEnd),
            3 => return Err("invalid pkt-line length 0003".to_owned()),
            4..=65520 => {
                let data_len = len - 4;
                if input.len() < data_len {
                    return Err("truncated pkt-line payload".to_owned());
                }
                packets.push(Pkt::Data(&input[..data_len]));
                input = &input[data_len..];
            }
            _ => return Err(format!("pkt-line length {len} exceeds maximum")),
        }
    }
    Ok(packets)
}

fn strip_lf(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

fn push_flush(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0000");
}

fn push_delim(out: &mut Vec<u8>) {
    out.extend_from_slice(b"0001");
}

fn push_pkt_line(out: &mut Vec<u8>, data: &[u8]) {
    let len = data.len() + 4;
    debug_assert!(len <= 65520);
    let hex_len = format!("{len:04x}");
    out.extend_from_slice(hex_len.as_bytes());
    out.extend_from_slice(data);
}

fn push_sideband(out: &mut Vec<u8>, channel: u8, data: &[u8], max_chunk: usize) {
    for chunk in data.chunks(max_chunk) {
        let len = chunk.len() + 5;
        let hex_len = format!("{len:04x}");
        out.extend_from_slice(hex_len.as_bytes());
        out.push(channel);
        out.extend_from_slice(chunk);
    }
}

fn decode_sha1_hex(hex_oid: &str) -> Result<Bytes, String> {
    if hex_oid.len() != 40
        || !hex_oid
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(format!("invalid object id {hex_oid:?}"));
    }
    hex::decode(hex_oid)
        .map(Bytes::from)
        .map_err(|_| format!("invalid object id {hex_oid:?}"))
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
        ] {
            assert_eq!(
                parse_route(&Method::GET, path, Some("service=git-upload-pack"), &empty),
                None,
                "{path} should not match"
            );
        }
    }

    #[test]
    fn pkt_line_roundtrip() {
        let mut buf = Vec::new();
        push_pkt_line(&mut buf, b"command=ls-refs\n");
        buf.extend_from_slice(b"0001");
        push_pkt_line(&mut buf, b"symrefs\n");
        push_flush(&mut buf);
        assert_eq!(
            parse_pkt_lines(&buf).unwrap(),
            vec![
                Pkt::Data(b"command=ls-refs\n"),
                Pkt::Delim,
                Pkt::Data(b"symrefs\n"),
                Pkt::Flush,
            ]
        );
        assert!(parse_pkt_lines(b"0003").is_err());
        assert!(parse_pkt_lines(b"000").is_err());
        assert!(parse_pkt_lines(b"0010short").is_err());
    }
}
