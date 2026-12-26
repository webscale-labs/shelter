use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Streams a deterministic `.tar.gz` Shelter-hosted pinned tree for a leased CI job (C2).
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
) -> Response {
    ci_runner_api::handle_pinned_tree(&state, headers, &params.id, &params.idx).await
}
