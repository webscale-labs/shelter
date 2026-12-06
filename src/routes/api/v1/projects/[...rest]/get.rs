use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::auth::ReadCaller;
use crate::server::rest;

/// `GET /api/v1/projects/{owner}/{name}/{resource}`: the REST API's project reads, for a browser
/// session, a bearer token, or an API token as the HTTP Basic password.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ReadCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
) -> Response {
    rest::project_get(&state, &caller.0.0, &params.rest, &query).await
}
