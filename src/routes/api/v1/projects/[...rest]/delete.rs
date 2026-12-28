use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::http::{HeaderMap, Method};
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::auth::RestOrDebugCaller;
use crate::server::rest;

/// The REST API's project deletions, for a browser session, a bearer token, or a job-scoped
/// `shld_` debug token strictly on `ci/jobs/{job_id}/...`.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<RestOrDebugCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    headers: HeaderMap,
) -> Response {
    let (method, body) = (Method::DELETE, Body::empty());
    rest::project_write_with_debug(
        &state,
        &caller.0.0,
        method,
        &params.rest,
        &query,
        &headers,
        body,
    )
    .await
}
