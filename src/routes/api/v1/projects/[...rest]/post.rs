use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::auth::ApiCaller;
use crate::server::rest;

/// `POST /api/v1/projects/{owner}/{name}/{resource}`: the REST API's project writes with a JSON
/// body (and query parameters such as a merge's `dry_run`), for a browser session or a bearer
/// token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    body: Body,
) -> Response {
    rest::project_post(&state, caller.0.0.user(), &params.rest, &query, body).await
}
