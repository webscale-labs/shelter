//! The HTTP layer of the Shelter protocol (specification §4–5). The native method files under
//! `src/routes/api/shelter/v1` hand their requests to these functions, and [`protobuf_errors`]
//! gives every protocol error response its protobuf body and shows protobuf responses to
//! browsers as JSON text.
//!
//! Every project endpoint is served by the catch-all route `/api/shelter/v1/projects/[...rest]`,
//! whose first two segments are the project path (`owner/name`) and the rest the endpoint:
//! `/api/shelter/v1/projects/{owner}/{name}` is the project itself and
//! `/api/shelter/v1/projects/{owner}/{name}/{endpoint}` its endpoints.

use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::Stream;
use futures::StreamExt as _;
use prost::Message;
use prost::Name;
use prost_reflect::DescriptorPool;
use prost_reflect::DynamicMessage;
use prost_reflect::SerializeOptions;
use shelter_proto::ObjectKind;
use shelter_proto::PROTOCOL_VERSION;
use shelter_proto::http::API_PREFIX;
use shelter_proto::http::API_ROOT;
use shelter_proto::http::CAPABILITY_ABORT_RECORD;
use shelter_proto::http::CAPABILITY_PROPOSALS;
use shelter_proto::http::CAPABILITY_SCHEDULED_DELETION;
use shelter_proto::http::CONTENT_TYPE_OBJECT;
use shelter_proto::http::CONTENT_TYPE_PROTOBUF;
use shelter_proto::http::ERROR_CODE_HEADER;
use shelter_proto::http::MAX_HAS_IDS;
use shelter_proto::http::MAX_PUSH_PACKS;
use shelter_proto::http::error_code;
use shelter_proto::ids::is_lower_hex;
use shelter_proto::pack::Encoding;
use shelter_proto::pack::parse_single_frame;
use shelter_proto::pb;
use tokio::io::AsyncWriteExt as _;
use tracing::Instrument as _;
use treat::axum::BoxError;
use treat::axum::body::Body;
use treat::axum::body::Bytes;
use treat::axum::body::HttpBody as _;
use treat::axum::extract::Request;
use treat::axum::http::HeaderMap;
use treat::axum::http::HeaderValue;
use treat::axum::http::Method;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::middleware::Next;
use treat::axum::response::IntoResponse;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::access;
use crate::server::auth::active_user;
use crate::server::ci_scratch;
use crate::server::entities::{project, user};
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch;
use crate::server::ingest;
use crate::server::ingest::Upload;
use crate::server::project::Project;
use crate::server::projects;
use crate::server::proposals;
use crate::server::push;
use crate::server::registry::Registry;
use crate::server::registry::check_guard;
use crate::server::settings_deletion;
use crate::server::storage::Listing;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::over_quota;
use crate::server::typeid::UserId;
use crate::server::visitors;

/// Largest body of a push, besides its inline pack.
const MAX_PUSH_BODY: u64 = 8 << 20;

/// An upload up to this size stays in memory.
const SMALL_UPLOAD: usize = 1 << 20;

/// Objects from this size on are sent as they are read.
const LARGE_OBJECT: u64 = 1 << 20;

/// Largest body that creates or edits a project.
const MAX_SETTINGS_BODY: u64 = 1 << 20;

/// Largest body of a request that only asks for objects (`fetch`, `has`, and `git-upload-pack`),
/// also unpacked. Anyone may send one to a public project.
pub const MAX_QUERY_BODY: u64 = 8 << 20;

/// Most fields of such a request: an empty one takes 2 bytes there, and 32 in memory.
pub const MAX_QUERY_ITEMS: usize = 200_000;

/// How long a body may bring nothing until its request fails.
const BODY_IDLE: Duration = Duration::from_secs(60);

/// Default and largest page size of the project listing.
const DEFAULT_LIST_LIMIT: usize = 100;
const MAX_LIST_LIMIT: usize = 1000;

pub struct Proto<T>(pub T);

impl<T: Message + Name> IntoResponse for Proto<T> {
    fn into_response(self) -> Response {
        let mut response = (
            [(header::CONTENT_TYPE, CONTENT_TYPE_PROTOBUF)],
            self.0.encode_to_vec(),
        )
            .into_response();
        response.extensions_mut().insert(MessageName::of::<T>());
        response
    }
}

/// Response extension naming the protobuf message of the body, which [`protobuf_errors`] renders
/// as JSON for browsers.
#[derive(Clone, Copy)]
pub struct MessageName(fn() -> String);

impl MessageName {
    pub fn of<T: Name>() -> Self {
        Self(T::full_name)
    }
}

/// The descriptors of every protobuf message, to render bodies as JSON.
static DESCRIPTORS: LazyLock<DescriptorPool> = LazyLock::new(|| {
    DescriptorPool::decode(pb::FILE_DESCRIPTOR_SET).expect("the embedded descriptor set is valid")
});

fn decode<T: Message + Default>(body: Bytes) -> ApiResult<T> {
    Ok(T::decode(body)?)
}

/// [`decode`] for a request that only asks for objects, with at most [`MAX_QUERY_ITEMS`] fields.
/// They are counted before any of them takes memory.
fn decode_query<T: Message + Default>(body: &Bytes) -> ApiResult<T> {
    let mut rest = &body[..];
    let mut items = 0;
    while !rest.is_empty() {
        let (tag, wire_type) = prost::encoding::decode_key(&mut rest)?;
        prost::encoding::skip_field(wire_type, tag, &mut rest, Default::default())?;
        items += 1;
        if items > MAX_QUERY_ITEMS {
            return Err(ApiError::too_large(format!(
                "the request lists more than {MAX_QUERY_ITEMS} items"
            )));
        }
    }
    decode(body.clone())
}

/// [`decode`] for a push. Its fields, those of its updates, and those of their targets are counted
/// before any of them takes memory.
fn decode_push(body: Bytes) -> ApiResult<pb::PushRequest> {
    /// Counts the fields of the message `body`, whose fields with the numbers in the first of
    /// `nested` are messages that the rest of `nested` describes.
    fn count(mut body: &[u8], nested: &[&[u32]], items: &mut usize) -> ApiResult<()> {
        while !body.is_empty() {
            *items += 1;
            if *items > MAX_QUERY_ITEMS {
                return Err(ApiError::too_large(format!(
                    "the push lists more than {MAX_QUERY_ITEMS} items"
                )));
            }
            let (tag, wire_type) = prost::encoding::decode_key(&mut body)?;
            let message = nested.first().is_some_and(|tags| tags.contains(&tag))
                && wire_type == prost::encoding::WireType::LengthDelimited;
            if message {
                let mut rest = body;
                let len = prost::encoding::decode_varint(&mut rest)?;
                let field = usize::try_from(len).ok().and_then(|len| rest.get(..len));
                // A length that is too large fails below.
                count(field.unwrap_or_default(), &nested[1..], items)?;
            }
            prost::encoding::skip_field(wire_type, tag, &mut body, Default::default())?;
        }
        Ok(())
    }
    // `bookmarks`, `tags`, and `proposals`; the `expected` and `new_target` of each.
    count(&body, &[&[2, 3, 8], &[2, 3]], &mut 0)?;
    decode(body)
}

/// The query parameters of a request, in order. `?base=` of a pack upload repeats.
pub type QueryPairs = Vec<(String, String)>;

/// The first value of the query parameter `name`, for the protocol and the REST API alike.
pub fn param<'a>(query: &'a QueryPairs, name: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The `Cache-Control` of a response that never changes, for its authenticated caller only:
/// only its project knows who may read it, so no shared cache may keep it.
pub const IMMUTABLE_PRIVATE: &str = "private, max-age=31536000, immutable";

/// [`IMMUTABLE_PRIVATE`] for a visitor, so of a public project ([`visitors::hold`]). A shared cache
/// checks no access, so it asks again after a minute, in case the project isn't public any more.
pub const IMMUTABLE_SHARED: &str = "public, max-age=31536000, s-maxage=60, immutable";

/// The `Cache-Control` of an answer that says nothing about caches: it is for its caller only.
pub const PRIVATE: HeaderValue = HeaderValue::from_static("private, no-store");

/// Keeps shared caches from storing what doesn't allow it. Some store an answer without a
/// `Cache-Control`, or with `no-cache`, also one to a request with credentials.
pub fn keep_private(headers: &mut HeaderMap) {
    let Some(value) = headers.get(header::CACHE_CONTROL) else {
        headers.insert(header::CACHE_CONTROL, PRIVATE);
        return;
    };
    let value = value.to_str().unwrap_or_default();
    let decided = value.split(',').any(|directive| {
        let directive = directive.trim().to_ascii_lowercase();
        ["public", "private", "no-store"].contains(&&*directive)
    });
    if !decided {
        let value = HeaderValue::from_str(&format!("private, {value}")).unwrap_or(PRIVATE);
        headers.insert(header::CACHE_CONTROL, value);
    }
}

/// The application layer that does [`keep_private`] for every answer under `/api/`.
pub async fn private_answers(request: Request, next: Next) -> Response {
    let api = request.uri().path().starts_with("/api/");
    let mut response = next.run(request).await;
    if api {
        keep_private(response.headers_mut());
    }
    response
}

/// The `Content-Disposition` that downloads a file as `name`, with quotes and backslashes
/// replaced; `None` when the name is no valid header value.
pub fn attachment(name: &str) -> Option<HeaderValue> {
    let disposition = format!(
        "attachment; filename=\"{}\"",
        name.replace(['"', '\\'], "_")
    );
    HeaderValue::from_str(&disposition).ok()
}

/// The application layer of the protocol: gives every error response under `/api/shelter` the
/// protobuf `Error` body and the `shelter-error-code` header that the specification requires
/// (§4.5), also the responses produced outside the handlers (paths without a route, unknown
/// methods, query rejections). The rest of `/api/` is not the protocol's and passes unchanged.
///
/// Treat answers a path with an empty segment, such as a trailing slash, with a redirect or no
/// route. The protocol makes such a project path invalid (§4.7), so this layer answers it first:
/// `400 bad_project_path` for a project path with an empty segment, `404 not_found` for each
/// other API path with one.
///
/// Browsers download `application/x-protobuf` instead of showing it, so a request that accepts
/// `text/html` gets each protobuf body, errors included, as pretty-printed JSON in `text/plain`.
pub async fn protobuf_errors(request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let in_protocol = path
        .strip_prefix(API_ROOT)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if !in_protocol {
        return next.run(request).await;
    }
    let as_text = accepts_html(request.headers());
    let response = if path.split('/').skip(1).any(str::is_empty) {
        empty_segment_error(path).into_response()
    } else {
        with_error_body(next.run(request).await).await
    };
    negotiate(response, as_text).await
}

/// Whether the request is a browser navigation.
fn accepts_html(headers: &HeaderMap) -> bool {
    headers.get_all(header::ACCEPT).iter().any(|value| {
        value
            .to_str()
            .is_ok_and(|value| value.contains("text/html"))
    })
}

/// The bytes of a response's `body`. It drops each piece, as [`visitors::hold`] needs.
async fn read_all(body: Body) -> Result<Vec<u8>, treat::axum::Error> {
    let mut chunks = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    Ok(bytes)
}

/// Marks a protobuf response as varying on `Accept`, and replaces its body with the JSON
/// rendering when `as_text` is set.
async fn negotiate(response: Response, as_text: bool) -> Response {
    let Some(&MessageName(full_name)) = response.extensions().get::<MessageName>() else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    parts
        .headers
        .append(header::VARY, HeaderValue::from_static("accept"));
    if !as_text {
        return Response::from_parts(parts, body);
    }
    let room = parts.extensions.remove::<visitors::Room>();
    let json = match read_all(body).await {
        Ok(body) => to_json(&full_name(), &body),
        Err(err) => Err(anyhow::Error::new(err).context("failed to read the response body")),
    };
    let json = match json {
        Ok(json) => json,
        Err(err) => return ApiError::from(err).into_response(),
    };
    parts.headers.remove(header::CONTENT_LENGTH);
    parts.headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    let response = Response::from_parts(parts, Body::from(json));
    match room {
        Some(room) => room
            .hold(response)
            .unwrap_or_else(|| visitors::busy().into_response()),
        None => response,
    }
}

/// Renders the protobuf message `full_name` encoded in `body` as pretty-printed JSON. It keeps
/// the field names of the `.proto` files, shows fields with default values, and writes 64-bit
/// integers as numbers; `bytes` fields are base64 as in the canonical JSON mapping.
fn to_json(full_name: &str, body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let descriptor = DESCRIPTORS
        .get_message_by_name(full_name)
        .with_context(|| format!("no descriptor for {full_name}"))?;
    let message = DynamicMessage::decode(descriptor, body)?;
    let options = SerializeOptions::new()
        .use_proto_field_name(true)
        .skip_default_fields(false)
        .stringify_64_bit_integers(false);
    let mut json = serde_json::Serializer::pretty(Vec::new());
    message.serialize_with_options(&mut json, &options)?;
    let mut json = json.into_inner();
    json.push(b'\n');
    Ok(json)
}

/// The error of the API path `path` that has an empty segment: `400 bad_project_path` when the
/// segment is in the project path or ends it (`owner/name/`), `404 not_found` otherwise.
fn empty_segment_error(path: &str) -> ApiError {
    let project_path = path
        .strip_prefix(API_PREFIX)
        .and_then(|path| path.strip_prefix("/projects/"))
        .map(|rest| {
            let mut parts = rest.splitn(3, '/');
            let owner = parts.next().unwrap_or_default();
            let name = parts.next();
            let endpoint = parts.next();
            let bad = owner.is_empty() || name.is_none_or(str::is_empty) || endpoint == Some("");
            (rest, bad)
        });
    match project_path {
        Some((rest, true)) => {
            ApiError::bad_request("bad_project_path", format!("invalid project path {rest:?}"))
        }
        _ => ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such endpoint"),
    }
}

/// Gives `response` the protobuf error body when it is an error response without one.
/// Redirects pass unchanged: their `Location` is their content.
async fn with_error_body(response: Response) -> Response {
    let status = response.status();
    if status.is_success()
        || status.is_informational()
        || status.is_redirection()
        || response.headers().contains_key(ERROR_CODE_HEADER)
    {
        return response;
    }
    let code = match status {
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::UNAUTHORIZED => "unauthorized",
        StatusCode::FORBIDDEN => error_code::FORBIDDEN,
        StatusCode::TOO_MANY_REQUESTS => "rate_limited",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::PAYLOAD_TOO_LARGE => error_code::TOO_LARGE,
        status if status.is_server_error() => "internal",
        _ => "bad_message",
    };
    let retry_after = response.headers().get(header::RETRY_AFTER).cloned();
    let message = match treat::axum::body::to_bytes(response.into_body(), 16 << 10).await {
        Ok(body) if !body.is_empty() => String::from_utf8_lossy(&body).trim().to_owned(),
        _ => status
            .canonical_reason()
            .unwrap_or("request failed")
            .to_owned(),
    };
    let mut response = ApiError::new(status, code, message).into_response();
    if let Some(retry_after) = retry_after {
        let headers = response.headers_mut();
        headers.insert(header::RETRY_AFTER, retry_after);
    }
    response
}

/// `GET /api/shelter/v1/info` (§5.1).
pub fn info(registry: &Registry) -> Proto<pb::ServerInfo> {
    let limits = registry.limits();
    Proto(pb::ServerInfo {
        server_version: concat!("shelter-server/", env!("CARGO_PKG_VERSION")).into(),
        api_versions: vec![PROTOCOL_VERSION],
        capabilities: vec![
            CAPABILITY_ABORT_RECORD.into(),
            CAPABILITY_PROPOSALS.into(),
            CAPABILITY_SCHEDULED_DELETION.into(),
        ],
        max_pack_size: limits.max_pack_size,
        max_inline_pack_size: limits.max_inline_pack_size,
        max_pack_decoded_size: limits.max_pack_decoded,
        max_pack_objects: limits.max_pack_objects,
        object_formats: vec![shelter_proto::git::FORMAT_NAME.into()],
    })
}

fn number_param(params: &QueryPairs, name: &str) -> ApiResult<Option<u64>> {
    param(params, name)
        .map(|value| {
            value.parse::<u64>().map_err(|_| {
                ApiError::bad_request("bad_message", format!("invalid {name} {value:?}"))
            })
        })
        .transpose()
}

/// `GET /api/shelter/v1/projects?prefix=P&after=A&limit=N` (§5.2). Subprojects and projects that
/// `caller` may not read are left out, and `next_after` is set only if a readable one follows.
pub async fn list_projects(
    state: &AppState,
    params: &QueryPairs,
    caller: &user::Model,
) -> ApiResult<Proto<pb::ProjectList>> {
    let prefix = param(params, "prefix").unwrap_or_default();
    let after = param(params, "after").unwrap_or_default();
    let limit = number_param(params, "limit")?.map_or(DEFAULT_LIST_LIMIT, |limit| {
        (limit as usize).clamp(1, MAX_LIST_LIMIT)
    });
    let mut projects = Vec::new();
    let mut from = after.to_owned();
    // One more than the page, so that a hidden project never announces a next page.
    let mut rows = limit + 1;
    while projects.len() <= limit {
        let (page, next) = state
            .registry
            .list(Listing::Projects, prefix, &from, rows)
            .await?;
        rows = MAX_LIST_LIMIT;
        projects.extend(access::readable_infos(&state.db, &caller.id, page).await?);
        if next.is_empty() {
            break;
        }
        from = next;
    }
    let next_after = if projects.len() > limit {
        projects.truncate(limit);
        projects[limit - 1].path.clone()
    } else {
        String::new()
    };
    Ok(Proto(pb::ProjectList {
        projects,
        next_after,
    }))
}

/// Splits `{owner}/{name}[/{endpoint}]` and validates the project path. A slash right after the
/// project path without an endpoint makes the path invalid.
fn split_project_path(rest: &str) -> ApiResult<(ProjectPath, &str)> {
    let invalid = |path: &str| {
        ApiError::bad_request("bad_project_path", format!("invalid project path {path:?}"))
    };
    let (path, endpoint) = match rest.match_indices('/').nth(1) {
        Some((at, _)) => (&rest[..at], &rest[at + 1..]),
        None => (rest, ""),
    };
    if endpoint.is_empty() && path.len() < rest.len() {
        return Err(invalid(rest));
    }
    let key = ProjectPath::parse(path).ok_or_else(|| invalid(path))?;
    Ok((key, endpoint))
}

/// An endpoint of a project: the path after `{owner}/{name}/`.
#[derive(Clone, Copy)]
enum Endpoint<'a> {
    /// The project itself.
    Project,
    View,
    Fetch,
    Has,
    Packs,
    Push,
    Ops,
    /// The scheduled deletion of the project.
    Deletion,
    /// `objects/{rest}`, where `rest` is `{kind}/{id}`.
    Objects(&'a str),
    /// `clones/{hash}`.
    Clones(&'a str),
}

impl<'a> Endpoint<'a> {
    fn parse(endpoint: &'a str) -> Option<Self> {
        Some(match endpoint {
            "" => Self::Project,
            "view" => Self::View,
            "fetch" => Self::Fetch,
            "has" => Self::Has,
            "packs" => Self::Packs,
            "push" => Self::Push,
            "ops" => Self::Ops,
            "deletion" => Self::Deletion,
            _ => match endpoint.split_once('/')? {
                ("objects", rest) => Self::Objects(rest),
                ("clones", hash) => Self::Clones(hash),
                _ => return None,
            },
        })
    }
}

/// The error of a request for `endpoint` that `method` does not serve: `405` for a known endpoint,
/// `404` for another.
fn no_endpoint(method: &Method, endpoint: &str) -> ApiError {
    if Endpoint::parse(endpoint).is_some() {
        ApiError::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            format!("{method} is not supported here"),
        )
    } else {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("unknown project endpoint {endpoint:?}"),
        )
    }
}

/// `GET /api/shelter/v1/projects/{rest}`, where `rest` is the decoded path after
/// `/api/shelter/v1/projects/`. A visitor (`caller` is `None`) reads public projects, within
/// [`visitors`]' limit.
pub async fn project_get(
    state: &AppState,
    rest: &str,
    params: &QueryPairs,
    headers: &HeaderMap,
    caller: Option<&user::Model>,
) -> ApiResult<Response> {
    let caller = caller.map(|caller| &caller.id);
    if caller.is_none() {
        // First, as only what is public needs a permit.
        access::check(state, None, &split_project_path(rest)?.0).await?;
    }
    let limit = &state.registry.caches().visitor_transfers;
    let permit = visitors::admit(limit, caller).await?;
    let response = read_project(state, rest, params, headers, caller).await?;
    Ok(visitors::hold(state, response, caller, permit))
}

/// The project at `key`, which `caller` may read, if it is the one that the `project_id` guard in
/// `params` names.
async fn guarded_project(
    state: &AppState,
    caller: Option<&UserId>,
    key: &ProjectPath,
    params: &QueryPairs,
) -> ApiResult<Arc<Project>> {
    let project = access::project(state, caller, key).await?;
    check_guard(key, project.id, query_guard(params))?;
    Ok(project)
}

async fn read_project(
    state: &AppState,
    rest: &str,
    params: &QueryPairs,
    headers: &HeaderMap,
    caller: Option<&UserId>,
) -> ApiResult<Response> {
    let (key, endpoint) = split_project_path(rest)?;
    let project = || guarded_project(state, caller, &key, params);
    match Endpoint::parse(endpoint) {
        Some(Endpoint::Project) => {
            let project = project().await?;
            project.refresh().await?;
            let mut info = project.info();
            let subprojects = project.storage.subprojects(project.id).await?;
            info.subprojects = subprojects.iter().map(ToString::to_string).collect();
            info.restores.clone_from(&project.restores);
            Ok(Proto(info).into_response())
        }
        Some(Endpoint::View) => match number_param(params, "op")? {
            None => view(project().await?, headers).await,
            Some(seq) => {
                let project = project().await?;
                // As in the list of the operations.
                caller.ok_or_else(access::sign_in_required)?;
                view_at(&project, seq).await
            }
        },
        Some(Endpoint::Ops) => {
            let project = project().await?;
            // It names the commits that were removed.
            caller.ok_or_else(access::sign_in_required)?;
            ops(project, params).await
        }
        Some(Endpoint::Clones(hash)) => fetch::clone_body(project().await?, hash, headers).await,
        Some(Endpoint::Objects(rest)) => match rest.split_once('/') {
            Some((kind, id)) => {
                let project = project().await?;
                object(state, project, kind, id, headers, caller).await
            }
            None => Err(no_endpoint(&Method::GET, endpoint)),
        },
        _ => Err(no_endpoint(&Method::GET, endpoint)),
    }
}

/// `POST /api/shelter/v1/projects/{rest}`, where `rest` is the decoded path after
/// `/api/shelter/v1/projects/`. A visitor (`caller` is `None`) may only fetch from public projects
/// and ask what they have, within [`visitors`]' limits. A create needs the owner segment
/// of the path to be the caller's username, or a server admin ([`check_owner`]), and makes the
/// caller the project's owner; uploads need any caller; a push is checked ref
/// by ref ([`push::publish`]). The endpoint name is checked before the body is read (§4.7).
pub async fn project_post(
    state: &AppState,
    rest: &str,
    params: QueryPairs,
    body: Body,
    caller: Option<&user::Model>,
) -> ApiResult<Response> {
    let (key, endpoint) = split_project_path(rest)?;
    let registry = &state.registry;
    let limits = registry.limits();
    let endpoint_kind = Endpoint::parse(endpoint);
    if let Some(read @ (Endpoint::Fetch | Endpoint::Has)) = endpoint_kind {
        let id = caller.map(|caller| &caller.id);
        // Before the body, which a caller without access needn't send, and again after it, which
        // may take long.
        check_request(state, id, &key, &params).await?;
        let (query, permit) = visitors::read_fetch(state, id, body).await?;
        let project = guarded_project(state, id, &key, &params).await?;
        let response = match read {
            Endpoint::Fetch => {
                let request: pb::FetchRequest = decode_query(&query.bytes)?;
                if id.is_none() {
                    check_wants(state, &project, &request.wants).await?;
                }
                let hidden = ci_scratch::fetchable(state, caller, &project, &request.wants).await?;
                fetch::fetch(project, request, hidden, id).await?
            }
            _ => {
                let request = decode_query(&query.bytes)?;
                Proto(has(&project, request, id.is_none()).await?).into_response()
            }
        };
        return Ok(visitors::hold(state, response, id, permit));
    }
    let caller = caller.ok_or_else(access::sign_in_required)?;
    match endpoint_kind {
        Some(Endpoint::Project) => {
            check_owner(caller, &key)?;
            let body = read_body(body, MAX_SETTINGS_BODY).await?;
            let request: pb::CreateProjectRequest = decode(body)?;
            let project = projects::create(state, &key, request, &caller.id).await?;
            tracing::info!(project = %key, user = %caller.id, "created project");
            Ok((StatusCode::CREATED, Proto(project.info())).into_response())
        }
        Some(Endpoint::Packs) => {
            check_request(state, Some(&caller.id), &key, &params).await?;
            let bases: Vec<String> = params
                .iter()
                .filter(|(name, _)| name == "base")
                .map(|(_, value)| value.clone())
                .collect();
            if bases.len() > MAX_PUSH_PACKS {
                return Err(ApiError::too_large(format!(
                    "an upload names at most {MAX_PUSH_PACKS} base packs"
                )));
            }
            let _permit = registry.caches().work.admit_upload(&caller.id).await?;
            let quota = limits.upload_quota;
            if registry.storage().uploaded_bytes(&caller.id).await? >= quota {
                return Err(over_quota(quota));
            }
            let dir = registry.storage().local_dir();
            let upload = spool_body(body, limits.max_pack_size, dir).await?;
            let project = guarded_project(state, Some(&caller.id), &key, &params).await?;
            let stored = ingest::receive_pack(&project, upload, &bases, &caller.id).await?;
            Ok(Proto(stored).into_response())
        }
        Some(Endpoint::Push) => {
            check_request(state, Some(&caller.id), &key, &params).await?;
            let permit = registry.caches().work.admit_upload(&caller.id).await?;
            let limit = limits.max_inline_pack_size.saturating_add(MAX_PUSH_BODY);
            let request = decode_push(read_body(body, limit).await?)?;
            let project = guarded_project(state, Some(&caller.id), &key, &params).await?;
            let span = tracing::info_span!("push", project = %project.key, user = %caller.id);
            let received = push::receive(&project, request, &caller.id)
                .instrument(span.clone())
                .await?;
            // On a task of its own: a client that disconnects must not keep what it pushed from
            // being indexed.
            let (state, caller) = (state.clone(), caller.id.clone());
            let publish = async move {
                let _permit = permit;
                let response = publish(&state, &project, received, &caller).await?;
                if response.accepted {
                    project.compact_soon();
                    index_push(&state, &project, &response, &caller).await;
                }
                ApiResult::Ok(response)
            };
            let pushed = tokio::spawn(publish.instrument(span));
            Ok(Proto(pushed.await.map_err(ApiError::internal)??).into_response())
        }
        _ => Err(no_endpoint(&Method::POST, endpoint)),
    }
}

/// Checks, before the body of a request arrives, that `caller` may read the project at `key`, and
/// that it is the one that the `project_id` guard in `params` names.
async fn check_request(
    state: &AppState,
    caller: Option<&UserId>,
    key: &ProjectPath,
    params: &QueryPairs,
) -> ApiResult<()> {
    access::check(state, caller, key).await?;
    if param(params, "project_id").is_none() {
        return Ok(());
    }
    let stored = state.registry.storage().project(key).await?;
    let id = stored.and_then(|stored| ProjectId::from_bytes(&stored.project_id));
    let id = id.ok_or_else(|| ApiError::project_not_found(key))?;
    check_guard(key, id, query_guard(params))
}

/// Brings the rows of `project` up to date with the push of `caller` that `response` answers.
async fn index_push(
    state: &AppState,
    project: &Arc<Project>,
    response: &pb::PushResponse,
    caller: &UserId,
) {
    let updated_at = project.current_op().timestamp_millis;
    mirror(state, &project.info(), updated_at, projects::advance).await;
    // The caller wrote the operation only when a ref changed.
    let wrote = response
        .results
        .iter()
        .any(|result| result.outcome() == pb::ref_update_result::Outcome::Updated);
    let actor = wrote.then(|| proposals::indexer::Actor {
        op_seq: response.op_seq,
        user: caller.clone(),
        by_hand: true,
    });
    if let Err(err) = proposals::indexer::index_project(state, project, actor).await {
        tracing::warn!(project = %project.key, "proposal indexing failed: {err}");
    }
}

/// The create rule (also of a move's destination): the owner segment of `key` must be the
/// caller's username, unless the caller is a server admin.
fn check_owner(caller: &user::Model, key: &ProjectPath) -> ApiResult<()> {
    if caller.is_admin || key.owner() == caller.username {
        return Ok(());
    }
    Err(ApiError::forbidden(format!(
        "{} may only create projects under {}/",
        caller.username, caller.username
    )))
}

/// Requires `caller` to maintain the existing project `key`
/// ([`projects::can_maintain`]) and returns it; a missing project is `project_not_found`.
async fn check_maintainer(
    state: &AppState,
    key: &ProjectPath,
    caller: &user::Model,
) -> ApiResult<Arc<Project>> {
    let project = access::project(state, &caller.id, key).await?;
    let project_id = proposals::rows::project_id(&project);
    let maintains = projects::can_maintain(&state.db, &project_id, caller).await?;
    if maintains {
        Ok(project)
    } else {
        Err(ApiError::forbidden(format!(
            "{} does not maintain project {key}",
            caller.username
        )))
    }
}

/// `PATCH /api/shelter/v1/projects/{rest}`: edits the project, or moves it to another path with
/// its subprojects. The caller must maintain the project; a change of the default bookmark
/// (trunk) needs a project admin ([`projects::project_admin`]), and a move needs the project's
/// owner or a server admin ([`projects::can_move`]). A move to another owner segment also follows
/// the create rule for the destination.
pub async fn project_patch(
    state: &AppState,
    rest: &str,
    body: Body,
    caller: &user::Model,
) -> ApiResult<Response> {
    let (key, endpoint) = split_project_path(rest)?;
    if !endpoint.is_empty() {
        return Err(no_endpoint(&Method::PATCH, endpoint));
    }
    let mut request: pb::UpdateProjectRequest = decode(read_body(body, MAX_SETTINGS_BODY).await?)?;
    let project = check_maintainer(state, &key, caller).await?;
    if let Some(bookmark) = &request.default_bookmark {
        // `""` means `main` (§5.13.2).
        let bookmark = if bookmark.is_empty() {
            "main"
        } else {
            bookmark
        };
        if bookmark == project.config.default_bookmark {
            // Unchanged: drop it, so the update cannot apply it over a concurrent change.
            request.default_bookmark = None;
        } else {
            let admin =
                projects::project_admin(&state.db, &proposals::rows::project_id(&project), caller)
                    .await?;
            if !admin {
                return Err(ApiError::forbidden(format!(
                    "only project admins can change the default bookmark of {key}"
                )));
            }
        }
    }
    // Nobody can move a subproject by itself, which the update refuses.
    if let Some(path) = &request.path
        && path != key.as_str()
        && key.parent().is_none()
    {
        let project_id = proposals::rows::project_id(&project);
        if !projects::can_move(&state.db, &project_id, caller).await? {
            return Err(ApiError::forbidden(format!(
                "only the owner of {key} or a server admin can rename or move it"
            )));
        }
        let to_owner = path.split('/').next().unwrap_or_default();
        if to_owner != key.owner() && !caller.is_admin && to_owner != caller.username {
            return Err(ApiError::forbidden(format!(
                "{} may only move projects under {}/",
                caller.username, caller.username
            )));
        }
    }
    // Checked once the project is known to exist (§5.13.1).
    check_guard(
        &key,
        project.id,
        project_id_guard(&std::mem::take(&mut request.project_id)),
    )?;
    // The rights are those on this project, not on another one that took the path since.
    let info = projects::update(state, &key, Ok(Some(project.id)), request).await?;
    Ok(Proto(info).into_response())
}

/// `DELETE /api/shelter/v1/projects/{rest}[?project_id=HEX]`: schedules the permanent deletion of
/// the project and its subprojects, or cancels it at the endpoint `deletion`
/// ([`settings_deletion`]). The caller must maintain the project.
pub async fn project_delete(
    state: &AppState,
    rest: &str,
    params: &QueryPairs,
    caller: &user::Model,
) -> ApiResult<Response> {
    let (key, endpoint) = split_project_path(rest)?;
    let cancel = match Endpoint::parse(endpoint) {
        Some(Endpoint::Project) => false,
        Some(Endpoint::Deletion) => true,
        _ => return Err(no_endpoint(&Method::DELETE, endpoint)),
    };
    let project = check_maintainer(state, &key, caller).await?;
    // Checked once the project is known to exist (§5.14).
    check_guard(&key, project.id, query_guard(params))?;
    if cancel {
        settings_deletion::cancel_deletion(state, project.id, &caller.id).await?;
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let delete_at_millis =
        settings_deletion::schedule_deletion(state, project.id, &caller.id).await?;
    let deletion = Proto(pb::ProjectDeletion { delete_at_millis });
    Ok((StatusCode::ACCEPTED, deletion).into_response())
}

/// The `project_id` guard in the query `params`: 32 lower-case hex characters, or absent for none.
pub(crate) fn query_guard(params: &QueryPairs) -> ApiResult<Option<ProjectId>> {
    match param(params, "project_id") {
        Some(hex) if !hex.is_empty() && is_lower_hex(hex) => hex::decode(hex)
            .map_err(|_| bad_project_id())
            .and_then(|bytes| project_id_guard(&bytes)),
        Some(_) => Err(bad_project_id()),
        None => Ok(None),
    }
}

/// Parses the `project_id` guard of an update or a delete: empty for none, else 16 bytes.
fn project_id_guard(bytes: &[u8]) -> ApiResult<Option<ProjectId>> {
    if bytes.is_empty() {
        return Ok(None);
    }
    ProjectId::from_bytes(bytes)
        .map(Some)
        .ok_or_else(bad_project_id)
}

fn bad_project_id() -> ApiError {
    ApiError::bad_request(
        "bad_project_id",
        "project_id must be 16 bytes (32 lower-case hex characters)",
    )
}

/// Writes the row of a project to the SeaORM `projects` table with `write`. Its records
/// are already committed, so a failure only delays the row until the next push or start.
async fn mirror<F>(
    state: &AppState,
    info: &pb::ProjectInfo,
    updated_at_millis: i64,
    write: impl AsyncFnOnce(&AppState, project::Model) -> Result<(), F>,
) where
    F: std::fmt::Display,
{
    let Some(row) = projects::from_info(info, updated_at_millis) else {
        return;
    };
    if let Err(err) = write(state, row).await {
        tracing::warn!(project = %info.path, "the projects table missed an update: {err}");
    }
}

/// Reads a body of at most `limit` bytes, which may be slow, but must not stop for [`BODY_IDLE`].
/// A larger one is refused before it is read if it says its length.
pub async fn read_body(body: Body, limit: u64) -> ApiResult<Bytes> {
    check_length(&body, limit)?;
    let chunks = steady_chunks(body);
    let limit_bytes = usize::try_from(limit).unwrap_or(usize::MAX);
    treat::axum::body::to_bytes(Body::from_stream(chunks), limit_bytes)
        .await
        .map_err(|err| {
            let err = err.into_inner();
            if err.is::<http_body_util::LengthLimitError>() {
                body_too_large(limit)
            } else {
                unreadable_body(&err)
            }
        })
}

/// The chunks of `body`, which fails when it brings nothing for [`BODY_IDLE`].
fn steady_chunks(body: Body) -> impl Stream<Item = Result<Bytes, BoxError>> {
    futures::stream::unfold(
        body.into_data_stream(),
        async |mut chunks| match tokio::time::timeout(BODY_IDLE, chunks.next()).await {
            Ok(chunk) => Some((chunk?.map_err(|err| err.into_inner()), chunks)),
            Err(stalled) => Some((Err(stalled.into()), chunks)),
        },
    )
}

/// [`read_body`] of an upload, which goes to a file in `dir` if it is large. The file has no name,
/// so it goes away with the upload.
async fn spool_body(body: Body, limit: u64, dir: &Path) -> ApiResult<Upload> {
    check_length(&body, limit)?;
    let mut chunks = std::pin::pin!(steady_chunks(body));
    let mut small = Vec::new();
    let mut file: Option<tokio::fs::File> = None;
    let mut len = 0;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|err| unreadable_body(&err))?;
        len += chunk.len() as u64;
        if len > limit {
            return Err(body_too_large(limit));
        }
        if file.is_none() && small.len() + chunk.len() > SMALL_UPLOAD {
            let new = file.insert(tokio::fs::File::from_std(tempfile::tempfile_in(dir)?));
            new.write_all(&std::mem::take(&mut small)).await?;
        }
        match &mut file {
            Some(file) => file.write_all(&chunk).await?,
            None => small.extend_from_slice(&chunk),
        }
    }
    Ok(match file {
        Some(mut file) => {
            file.flush().await?;
            Upload::File(file.into_std().await, len)
        }
        None => Upload::Memory(small.into()),
    })
}

/// Refuses a body that says that it is longer than `limit`.
pub fn check_length(body: &Body, limit: u64) -> ApiResult<()> {
    if body.size_hint().lower() > limit {
        return Err(body_too_large(limit));
    }
    Ok(())
}

pub fn body_too_large(limit: u64) -> ApiError {
    ApiError::too_large(format!("request body exceeds the limit of {limit} bytes"))
}

pub fn body_timeout() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        "request_timeout",
        "the request body took too long to arrive",
    )
}

/// The error of a body that broke off with `err`.
pub fn unreadable_body(err: &treat::axum::BoxError) -> ApiError {
    let mut cause: Option<&dyn std::error::Error> = Some(&**err);
    while let Some(err) = cause {
        if err.is::<tokio::time::error::Elapsed>() {
            return body_timeout();
        }
        cause = err.source();
    }
    ApiError::bad_request("bad_message", format!("failed to read request body: {err}"))
}

/// `GET .../view`. Supports `If-None-Match` with the `ETag` of a previous
/// response, so polling for changes is cheap.
async fn view(project: Arc<Project>, headers: &HeaderMap) -> ApiResult<Response> {
    project.refresh().await?;
    let mut view = project.current_view();
    view.restores.clone_from(&project.restores);
    // After a restore, the numbers of the operations that are lost are given again.
    let restore = view.restores.last().map(|restore| hex::encode(&restore.id));
    let restore = restore.map_or_else(String::new, |id| format!("-{id}"));
    let etag = format!("\"op-{}{restore}\"", view.op_seq);
    let etag_header = HeaderValue::from_str(&etag).expect("hex and a number are a valid value");
    let no_cache = HeaderValue::from_static("private, no-cache");
    let headers_of_both = [
        (header::ETAG, etag_header),
        (header::CACHE_CONTROL, no_cache),
    ];
    if if_none_match(headers, &etag) {
        return Ok((StatusCode::NOT_MODIFIED, headers_of_both).into_response());
    }
    Ok((headers_of_both, Proto(view)).into_response())
}

/// `GET .../view?op={seq}`: the refs after that operation.
async fn view_at(project: &Project, seq: u64) -> ApiResult<Response> {
    let op = project.read_op(seq).await?;
    let op = op.ok_or_else(|| {
        let message = format!("project {} has no operation {seq}", project.key);
        ApiError::not_found("unknown_operation", message)
    })?;
    Ok(Proto(fetch::view_of(&op)).into_response())
}

/// Refuses a visitor who asks for a commit that isn't public, as if it didn't exist.
async fn check_wants(state: &AppState, project: &Project, wants: &[Bytes]) -> ApiResult<()> {
    match visitors::first_hidden(state, project, wants.iter().map(|id| &id[..])).await? {
        Some(id) => Err(fetch::unknown_commit(id)),
        None => Ok(()),
    }
}

/// Which of the commits the project has; for a `visitor`, which ones its refs reach.
async fn has(
    project: &Project,
    request: pb::HasRequest,
    visitor: bool,
) -> ApiResult<pb::HasResponse> {
    if request.commit_ids.len() > MAX_HAS_IDS {
        return Err(ApiError::too_large(format!(
            "has request lists {} commit ids; the limit is {MAX_HAS_IDS}",
            request.commit_ids.len()
        )));
    }
    project.refresh().await?;
    let mut bitmap = vec![0u8; request.commit_ids.len().div_ceil(8)];
    for (i, id) in request.commit_ids.iter().enumerate() {
        if project.has_object(ObjectKind::Commit, id) && (!visitor || project.refs_reach(id)) {
            bitmap[i / 8] |= 1 << (i % 8);
        }
    }
    Ok(pb::HasResponse {
        bitmap: bitmap.into(),
    })
}

/// Publishes a push of the user `caller` with the rights that they have when it is written.
async fn publish(
    state: &AppState,
    project: &Arc<Project>,
    received: push::Received,
    caller: &UserId,
) -> ApiResult<pb::PushResponse> {
    let context = || {
        let (state, caller, key) = (state.clone(), caller.clone(), project.key.clone());
        let project_id = proposals::rows::project_id(project);
        async move {
            let caller = active_user(&state, &caller).await?;
            if !access::may_read(&state.db, &caller.id, &project_id).await? {
                return Err(ApiError::project_not_found(&key));
            }
            Ok(proposals::access::push_context(&state.db, &project_id, &caller).await?)
        }
        .boxed()
    };
    received.publish(project, &context).await
}

/// `GET .../ops?limit=N&before=S`: newest first.
async fn ops(project: Arc<Project>, params: &QueryPairs) -> ApiResult<Response> {
    project.refresh().await?;
    let limit = number_param(params, "limit")?.unwrap_or(20).clamp(1, 1000);
    let latest = project.current_op().seq;
    let start = match number_param(params, "before")? {
        Some(0) => None,
        Some(before) => Some((before - 1).min(latest)),
        None => Some(latest),
    };
    let Some(start) = start else {
        return Ok(Proto(pb::OperationLog::default()).into_response());
    };
    let mut operations = Vec::new();
    let mut seq = start;
    while (operations.len() as u64) < limit {
        if let Some(op) = project.read_op(seq).await? {
            operations.push(pb::OperationSummary {
                seq: op.seq,
                timestamp_millis: op.timestamp_millis,
                description: op.description,
                client: op.client,
                changes: op.changes,
                added_packs: op.added_packs,
            });
        }
        if seq == 0 {
            break;
        }
        seq -= 1;
    }
    Ok(Proto(pb::OperationLog { operations }).into_response())
}

/// `GET .../objects/{kind}/{id}`: the raw Git object body.
///
/// Objects are content-addressed and immutable, so clients may cache
/// responses forever ([`IMMUTABLE_PRIVATE`]). A visitor (`caller` is `None`) gets only the
/// commits that are public ([`visitors::is_public`]): which commits have a tree or a file
/// would take a walk of them all. Objects stored
/// zstd-compressed are sent exactly as stored, with `Content-Encoding: zstd`,
/// to clients that accept it, so serving them costs no CPU.
async fn object(
    state: &AppState,
    project: Arc<Project>,
    kind: &str,
    id: &str,
    headers: &HeaderMap,
    caller: Option<&UserId>,
) -> ApiResult<Response> {
    let kind = ObjectKind::from_name(kind).ok_or_else(|| {
        ApiError::bad_request("bad_kind", format!("unknown object kind {kind:?}"))
    })?;
    let id = hex::decode(id)
        .ok()
        .filter(|id| id.len() == project.id_len())
        .ok_or_else(|| {
            ApiError::bad_request("bad_object_id", format!("invalid object id {id:?}"))
        })?;
    if caller.is_none() && kind != ObjectKind::Commit {
        return Err(access::sign_in_required());
    }
    if !project.has_object(kind, &id)
        || (caller.is_none() && !visitors::is_public(state, &project, &id).await?)
    {
        return Err(ApiError::not_found(
            "object_not_found",
            format!("{kind} {} not found", hex::encode(&id)),
        ));
    }
    let etag_text = format!("\"{}\"", hex::encode(&id));
    let etag = HeaderValue::from_str(&etag_text).expect("hex is a valid header value");
    let cache_headers = [
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static(IMMUTABLE_PRIVATE),
        ),
        (header::ETAG, etag.clone()),
        (header::VARY, HeaderValue::from_static("Accept-Encoding")),
    ];
    if if_none_match(headers, &etag_text) {
        return Ok((StatusCode::NOT_MODIFIED, cache_headers).into_response());
    }
    let content_type = (
        header::CONTENT_TYPE,
        HeaderValue::from_static(CONTENT_TYPE_OBJECT),
    );
    if let Some(loc) = project.locate(kind, &id)
        && loc.encoding == Encoding::Zstd
        && accepts_zstd(headers)
    {
        let encoding = (header::CONTENT_ENCODING, HeaderValue::from_static("zstd"));
        if u64::from(loc.len) > LARGE_OBJECT {
            let (len, data) = project.stream_stored(loc, kind, &id).await?;
            let len = (header::CONTENT_LENGTH, HeaderValue::from(len));
            let headers = [content_type, encoding, len];
            return Ok((cache_headers, headers, Body::from_stream(data)).into_response());
        }
        let frame_bytes = project.read_frame_bytes(&loc).await?;
        let frame = parse_single_frame(&frame_bytes).map_err(ApiError::internal)?;
        let data = frame_bytes.slice_ref(frame.data);
        return Ok((cache_headers, [content_type, encoding], data).into_response());
    }
    if project.payload_size(kind, &id).await? > LARGE_OBJECT {
        let (len, payload) = project.stream_payload(kind, &id).await?;
        let len = (header::CONTENT_LENGTH, HeaderValue::from(len));
        let payload = Body::from_stream(payload);
        return Ok((cache_headers, [content_type, len], payload).into_response());
    }
    let payload = project.read_payload(None, kind, &id).await?;
    Ok((cache_headers, [content_type], payload).into_response())
}

fn accepts_zstd(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case("zstd"))
                && !parts.any(|param| param.replace(' ', "") == "q=0")
        })
}

/// Evaluates `If-None-Match` against a strong `etag` (with quotes) using
/// weak comparison: `*` matches, `W/` prefixes are ignored, and every
/// comma-separated tag in every header value is tried.
pub fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == etag)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Failures from outside the handlers, such as treat-auth's (a refused user, a rate-limited
    /// bearer token), get protocol codes for their statuses.
    #[tokio::test]
    async fn error_bodies_name_auth_failures() {
        for (status, code) in [
            (StatusCode::UNAUTHORIZED, "unauthorized"),
            (StatusCode::FORBIDDEN, "forbidden"),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            (StatusCode::IM_A_TEAPOT, "bad_message"),
        ] {
            let refused = (status, [(header::RETRY_AFTER, "7")], "no");
            let response = with_error_body(refused.into_response()).await;
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[ERROR_CODE_HEADER], code);
            assert_eq!(response.headers()[header::RETRY_AFTER], "7");
        }
    }
}
