//! The JSON REST API under `/api/v1`, outside the Shelter protocol (which lives under
//! `/api/shelter/v1`, see [`crate::server::api`]). Native method files under
//! `src/routes/api/v1` hand their requests to these functions.
//!
//! Project resources follow the protocol's routing: the catch-all route
//! `/api/v1/projects/[...rest]` splits its path segments at the first `-` segment into the
//! project path and the resource. Segments are percent-decoded one by one, so a revision with a
//! `/` (a bookmark like `feature/x`) is one segment when its `/` is encoded as `%2F`:
//!
//! | Resource | Response |
//! | --- | --- |
//! | `refs` | [`ProjectRefs`](crate::server::reads::ProjectRefs) |
//! | `revisions/{rev…}` | [`CommitView`](crate::server::reads::CommitView) of the one commit `rev` names; the rest of the path is the revision |
//! | `log?revset=R&offset=N&limit=N` | [`LogPage`](crate::server::reads::LogPage) |
//! | `commits/{commit id}` | [`CommitView`](crate::server::reads::CommitView) |
//! | `files/{rev}[/{path…}]` | [`PathView`](crate::server::reads::PathView): a directory's entries or a file |
//! | `raw/{rev}/{path…}` | the file's bytes |
//! | `diff/{rev…}` | [`DiffView`](crate::server::reads::DiffView) of the one commit `rev` names, against its parents |
//! | `compare/{from}/{to}` | [`DiffView`](crate::server::reads::DiffView) from `from`'s tree to `to`'s |
//! | `conflicts/{rev}` | [`CommitConflicts`](crate::server::reads::CommitConflicts): the conflicted paths of the one commit `rev` names |
//! | `conflicts/{rev}/{path…}` | [`ConflictDetail`](crate::server::reads::ConflictDetail): the conflict at the path, as regions |
//! | `flake/{rev}` | [`FlakeView`](crate::server::reads::FlakeView) of the one commit `rev` names; `no_flake` (404) when it has neither `flake.nix` nor `flake.lock` |
//! | `proposals?state=open\|draft\|merged\|closed&author=U&source_ref=R&offset=N&limit=N` | [`ProposalPage`](crate::server::proposals::dto::ProposalPage), most recently updated first (at most 100 per page) |
//! | `proposals/{n}` | [`ProposalDetail`](crate::server::proposals::dto::ProposalDetail) of proposal `#n` (`proposal_not_found`, 404) |
//!
//! Every request needs a caller ([`ApiCaller`](crate::server::auth::ApiCaller): a browser
//! session or a bearer token), who is also the viewer of a proposal's merge gates.
//!
//! Writes (`POST`, `PATCH`, `PUT`, `DELETE`) route like the reads. A `POST`, `PATCH`, or `PUT`
//! body is JSON of at most [`MAX_JSON_BODY`] bytes (`413 too_large`, else `400 bad_json`); an
//! empty body reads as `null`, which a body of optional fields takes as `{}`. The project must
//! exist (`404 project_not_found`). The proposal lifecycle
//! ([`service`](crate::server::proposals::service)) answers each with a
//! [`ProposalDetail`](crate::server::proposals::dto::ProposalDetail):
//!
//! | Write | Body | Effect |
//! | --- | --- | --- |
//! | `POST proposals` | [`CreateProposal`](crate::server::proposals::service::CreateProposal) | opens a proposal (`201`) |
//! | `PATCH proposals/{n}` | [`ProposalPatch`](crate::server::proposals::service::ProposalPatch) | edits the title, body, or state (`draft`, `open` also reopening, `closed`) |
//! | `PUT proposals/{n}/cuts/{change_id}` | `{ "replaces"?: change_id }` | adds a cut point, or moves the one at `replaces` |
//! | `DELETE proposals/{n}/cuts/{change_id}` | — | removes a cut point |
//!
//! Other writes answer `404 not_found`.
//!
//! Every error is a JSON body `{"code": "...", "message": "..."}` with its status.

use jj_lib::object_id::ObjectId as _;
use sea_orm::ColumnTrait as _;
use sea_orm::EntityTrait as _;
use sea_orm::QueryFilter as _;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use treat::axum::Json;
use treat::axum::body::Body;
use treat::axum::http::HeaderValue;
use treat::axum::http::Method;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::response::IntoResponse as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::entities::project;
use crate::server::entities::user;
use crate::server::enums::ProposalState;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::proposals::service;
use crate::server::proposals::service::CreateProposal;
use crate::server::proposals::service::ProposalFilter;
use crate::server::proposals::service::ProposalPatch;
use crate::server::reads;
use crate::server::repo::files;

/// Largest JSON body of a REST write.
pub const MAX_JSON_BODY: u64 = 1 << 20;

/// The JSON body of every REST error.
#[derive(Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
}

/// The response of a REST error.
pub fn error_response(err: ApiError) -> Response {
    if err.status.is_server_error() {
        tracing::error!(code = err.code, "{}", err.message);
    }
    let body = ErrorBody {
        code: err.code,
        message: &err.message,
    };
    (err.status, Json(body)).into_response()
}

fn json<T: Serialize>(value: &T) -> Response {
    Json(value).into_response()
}

/// `GET /api/v1/projects/{segments…}` by `caller`, with the decoded path segments after
/// `/api/v1/projects/`.
pub async fn project_get(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    query: &QueryPairs,
) -> Response {
    resource(state, caller, segments, query)
        .await
        .unwrap_or_else(error_response)
}

async fn resource(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    query: &QueryPairs,
) -> ApiResult<Response> {
    let (path, resource) = split_resource(segments);
    let path = reads::project_path(&path.join("/"))?;
    match resource {
        [name] if name == "proposals" => {
            let filter = ProposalFilter {
                state: param(query, "state").map(proposal_state).transpose()?,
                author: param(query, "author").map(str::to_owned),
                source_ref: param(query, "source_ref").map(str::to_owned),
                offset: number(query, "offset")?.map_or(0, |offset| offset as u64),
                limit: number(query, "limit")?.map(|limit| limit as u64),
            };
            Ok(json(&service::list(state, caller, &path, filter).await?))
        }
        [name, n] if name == "proposals" => {
            let number = proposal_number(n)?;
            Ok(json(&service::detail(state, caller, &path, number).await?))
        }
        [name] if name == "refs" => Ok(json(&reads::refs(state, &path).await?)),
        [name] if name == "log" => {
            let revset = param(query, "revset");
            let offset = number(query, "offset")?.unwrap_or(0);
            let limit = number(query, "limit")?;
            Ok(json(
                &reads::log(state, &path, revset, offset, limit).await?,
            ))
        }
        [name, rev @ ..] if name == "revisions" && !rev.is_empty() => {
            Ok(json(&reads::resolve(state, &path, &rev.join("/")).await?))
        }
        [name, id] if name == "commits" => Ok(json(&reads::commit(state, &path, id).await?)),
        [name, rev @ ..] if name == "diff" && !rev.is_empty() => {
            Ok(json(&reads::diff(state, &path, &rev.join("/")).await?))
        }
        [name, rev] if name == "conflicts" => Ok(json(&reads::conflicts(state, &path, rev).await?)),
        [name, rev, file @ ..] if name == "conflicts" => {
            let detail = reads::conflict(state, &path, rev, &file.join("/")).await?;
            Ok(json(&detail))
        }
        [name, from, to] if name == "compare" => {
            Ok(json(&reads::compare(state, &path, from, to).await?))
        }
        [name, rev] if name == "flake" => match reads::flake(state, &path, Some(rev)).await? {
            Some(view) => Ok(json(&view)),
            None => Err(ApiError::not_found(
                "no_flake",
                format!("{rev} has neither flake.nix nor flake.lock"),
            )),
        },
        [name, rev, file @ ..] if name == "files" => {
            let view = reads::browse(state, &path, Some(rev), &file.join("/")).await?;
            Ok(json(&view))
        }
        [name, rev, file @ ..] if name == "raw" && !file.is_empty() => {
            let file_path = file.join("/");
            let raw = reads::raw(state, &path, rev, &file_path).await?;
            Ok(raw_response(rev, &file_path, raw))
        }
        _ => Err(unknown_resource(&Method::GET, resource)),
    }
}

/// `POST /api/v1/projects/{segments…}` by `caller`, with a JSON body.
pub async fn project_post(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    body: Body,
) -> Response {
    write(state, caller, Method::POST, segments, Some(body))
        .await
        .unwrap_or_else(error_response)
}

/// `PATCH /api/v1/projects/{segments…}` by `caller`, with a JSON body.
pub async fn project_patch(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    body: Body,
) -> Response {
    write(state, caller, Method::PATCH, segments, Some(body))
        .await
        .unwrap_or_else(error_response)
}

/// `PUT /api/v1/projects/{segments…}` by `caller`, with a JSON body.
pub async fn project_put(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
    body: Body,
) -> Response {
    write(state, caller, Method::PUT, segments, Some(body))
        .await
        .unwrap_or_else(error_response)
}

/// `DELETE /api/v1/projects/{segments…}` by `caller`.
pub async fn project_delete(
    state: &AppState,
    caller: &user::Model,
    segments: &[String],
) -> Response {
    write(state, caller, Method::DELETE, segments, None)
        .await
        .unwrap_or_else(error_response)
}

/// A write by `caller` to the project resource that `segments` name. It checks the project path,
/// reads the JSON body (none for `DELETE`), and finds the project before it dispatches on the
/// resource.
async fn write(
    state: &AppState,
    caller: &user::Model,
    method: Method,
    segments: &[String],
    body: Option<Body>,
) -> ApiResult<Response> {
    let (path, resource) = split_resource(segments);
    let path = reads::project_path(&path.join("/"))?;
    let value = match body {
        Some(body) => read_json(body).await?,
        None => serde_json::Value::Null,
    };
    let project = project::Entity::find()
        .filter(project::Column::Path.eq(path.as_str()))
        .one(&state.db)
        .await
        .map_err(ApiError::internal)?
        .ok_or_else(|| {
            ApiError::not_found("project_not_found", format!("project {path} not found"))
        })?;
    tracing::info!(
        user = %caller.id,
        project = %project.id,
        %method,
        resource = resource.join("/"),
        "REST write"
    );
    match (&method, resource) {
        (&Method::POST, [name]) if name == "proposals" => {
            let input: CreateProposal = from_json(value)?;
            let detail = service::create(state, caller, &path, input).await?;
            Ok((StatusCode::CREATED, Json(detail)).into_response())
        }
        (&Method::PATCH, [name, n]) if name == "proposals" => {
            let patch: ProposalPatch = from_json(value)?;
            let number = proposal_number(n)?;
            Ok(json(
                &service::update(state, caller, &path, number, patch).await?,
            ))
        }
        (&Method::PUT, [name, n, cuts, change]) if name == "proposals" && cuts == "cuts" => {
            let body: CutBody = from_json(value)?;
            let number = proposal_number(n)?;
            let replaces = body.replaces.as_deref();
            let detail = service::set_cut(state, caller, &path, number, change, replaces).await?;
            Ok(json(&detail))
        }
        (&Method::DELETE, [name, n, cuts, change]) if name == "proposals" && cuts == "cuts" => {
            let number = proposal_number(n)?;
            Ok(json(
                &service::remove_cut(state, caller, &path, number, change).await?,
            ))
        }
        _ => Err(unknown_resource(&method, resource)),
    }
}

/// The body of `PUT proposals/{n}/cuts/{change_id}`.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CutBody {
    /// The cut point to move to `change_id`.
    replaces: Option<String>,
}

/// Decodes a JSON body; `null` (an empty body) reads as `{}`.
fn from_json<T: DeserializeOwned>(value: serde_json::Value) -> ApiResult<T> {
    let value = if value.is_null() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        value
    };
    serde_json::from_value(value)
        .map_err(|err| ApiError::bad_request("bad_json", format!("invalid request body: {err}")))
}

/// The number of a proposal in a path; anything else names no proposal.
fn proposal_number(text: &str) -> ApiResult<i32> {
    text.parse::<i32>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::not_found("proposal_not_found", format!("no proposal #{text}")))
}

/// A proposal state in a query.
fn proposal_state(text: &str) -> ApiResult<ProposalState> {
    ProposalState::parse(text).ok_or_else(|| {
        ApiError::bad_request(
            "bad_parameter",
            format!("state must be draft, open, merged, or closed, not {text:?}"),
        )
    })
}

/// Reads a JSON body of at most [`MAX_JSON_BODY`] bytes; an empty body is `null`.
async fn read_json(body: Body) -> ApiResult<serde_json::Value> {
    let bytes = api::read_body(body, MAX_JSON_BODY).await?;
    if bytes.is_empty() {
        return Ok(serde_json::Value::Null);
    }
    serde_json::from_slice(&bytes)
        .map_err(|err| ApiError::bad_request("bad_json", format!("invalid JSON body: {err}")))
}

/// Splits the path segments at the first `-` segment into the project path and the resource.
fn split_resource(segments: &[String]) -> (&[String], &[String]) {
    match segments.iter().position(|segment| segment == "-") {
        Some(at) => (&segments[..at], &segments[at + 1..]),
        None => (segments, &[]),
    }
}

/// The `404 not_found` of a resource that `method` does not serve.
fn unknown_resource(method: &Method, resource: &[String]) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("unknown project resource {method} {:?}", resource.join("/")),
    )
}

/// The response of a raw file. Content that a browser would run (HTML, script) is never sent
/// with its own type: only images and plain text are, and everything else is a download. The
/// sandbox CSP keeps an SVG's scripts from running. The bytes are sent as read, without a copy.
///
/// Only a revision that can name nothing but the commit it resolved to (its full ID, or
/// `commit_id(<full ID>)`) is cached as immutable: a bookmark may have a name like a commit ID.
/// Every response needs a session or a token, so no shared cache may keep it.
fn raw_response(rev: &str, file_path: &str, raw: reads::RawFile) -> Response {
    let name = file_path.rsplit('/').next().unwrap_or(file_path);
    let content_type = raw_content_type(name, &raw.bytes);
    let hex = raw.commit_id.hex();
    let immutable = rev == hex || rev == format!("commit_id({hex})");
    let mut response = raw.bytes.into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable {
            "private, max-age=31536000, immutable"
        } else {
            "private, no-cache"
        }),
    );
    if content_type == "application/octet-stream" {
        let disposition = format!(
            "attachment; filename=\"{}\"",
            name.replace(['"', '\\'], "_")
        );
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            headers.insert(header::CONTENT_DISPOSITION, value);
        }
    }
    response
}

/// The content type a raw file is served with.
fn raw_content_type(name: &str, bytes: &[u8]) -> &'static str {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("ico") => "image/x-icon",
        Some("svg") => "image/svg+xml",
        _ if files::text(bytes, false).is_some() => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// The last value of the query parameter `name`.
fn param<'a>(query: &'a QueryPairs, name: &str) -> Option<&'a str> {
    query
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

/// The query parameter `name` as a non-negative number.
fn number(query: &QueryPairs, name: &str) -> ApiResult<Option<usize>> {
    param(query, name)
        .map(|value| {
            value.parse().map_err(|_| {
                ApiError::bad_request(
                    "bad_parameter",
                    format!("{name} must be a non-negative number, not {value:?}"),
                )
            })
        })
        .transpose()
}
