//! The JSON REST API under `/api/v1`, outside the Shelter protocol (which lives under
//! `/api/shelter/v1`, see [`crate::server::api`]). Native method files under
//! `src/routes/api/v1` hand their requests to these functions.
//!
//! Project resources follow the protocol's routing: the catch-all route
//! `/api/v1/projects/[...rest]` splits its path at the first `/-/` into the project path and the
//! resource:
//!
//! | Resource | Response |
//! | --- | --- |
//! | `refs` | [`ProjectRefs`](crate::server::reads::ProjectRefs) |
//! | `revisions/{rev}` | [`CommitView`](crate::server::reads::CommitView) of the one commit `rev` names |
//! | `log?revset=R&offset=N&limit=N` | [`LogPage`](crate::server::reads::LogPage) |
//! | `commits/{commit id}` | [`CommitView`](crate::server::reads::CommitView) |
//!
//! Every error is a JSON body `{"code": "...", "message": "..."}` with its status.

use serde::Serialize;
use treat::axum::Json;
use treat::axum::http::StatusCode;
use treat::axum::response::IntoResponse as _;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::api::split_project_path;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::reads;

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

/// `GET /api/v1/projects/{rest}`, where `rest` is the decoded path after `/api/v1/projects/`.
pub async fn project_get(state: &AppState, rest: &str, query: &QueryPairs) -> Response {
    resource(state, rest, query)
        .await
        .unwrap_or_else(error_response)
}

async fn resource(state: &AppState, rest: &str, query: &QueryPairs) -> ApiResult<Response> {
    let (path, resource) = split_project_path(rest)?;
    if resource == "refs" {
        return Ok(json(&reads::refs(state, &path).await?));
    }
    if resource == "log" {
        let revset = param(query, "revset");
        let offset = number(query, "offset")?.unwrap_or(0);
        let limit = number(query, "limit")?;
        return Ok(json(
            &reads::log(state, &path, revset, offset, limit).await?,
        ));
    }
    if let Some(rev) = resource
        .strip_prefix("revisions/")
        .filter(|rev| !rev.is_empty())
    {
        return Ok(json(&reads::resolve(state, &path, rev).await?));
    }
    if let Some(id) = resource
        .strip_prefix("commits/")
        .filter(|id| !id.is_empty())
    {
        return Ok(json(&reads::commit(state, &path, id).await?));
    }
    Err(ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        format!("unknown project resource {resource:?}"),
    ))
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
