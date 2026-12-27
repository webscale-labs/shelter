use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Gives a leased job the closure or a state file of its effect.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
) -> Response {
    ci_runner_api::handle_get_file(&state, headers, &params.id, &params.kind, &params.name).await
}
