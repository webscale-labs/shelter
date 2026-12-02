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
//!
//! Every error is a JSON body `{"code": "...", "message": "..."}` with its status.

use jj_lib::object_id::ObjectId as _;
use serde::Serialize;
use treat::axum::Json;
use treat::axum::http::HeaderValue;
use treat::axum::http::StatusCode;
use treat::axum::http::header;
use treat::axum::response::IntoResponse as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::reads;
use crate::server::repo::files;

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

/// `GET /api/v1/projects/{segments…}`, with the decoded path segments after `/api/v1/projects/`.
pub async fn project_get(state: &AppState, segments: &[String], query: &QueryPairs) -> Response {
    resource(state, segments, query)
        .await
        .unwrap_or_else(error_response)
}

async fn resource(
    state: &AppState,
    segments: &[String],
    query: &QueryPairs,
) -> ApiResult<Response> {
    let separator = segments.iter().position(|segment| segment == "-");
    let (path, resource) = match separator {
        Some(at) => (&segments[..at], &segments[at + 1..]),
        None => (segments, &[][..]),
    };
    let path = reads::project_path(&path.join("/"))?;
    match resource {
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
        _ => Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            format!("unknown project resource {:?}", resource.join("/")),
        )),
    }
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
