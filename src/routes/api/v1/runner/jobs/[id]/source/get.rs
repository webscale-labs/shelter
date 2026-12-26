use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Streams the deterministic `.tar.gz` commit checkout for a leased CI job.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
) -> Response {
    ci_runner_api::handle_source(&state, headers, &params.id).await
}
