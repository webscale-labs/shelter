use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Records the final status, manifest, report, and log tail of a leased CI job.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Response {
    ci_runner_api::handle_complete(&state, headers, &params.id, body).await
}
