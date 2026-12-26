use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Long-polls for a matching CI job (`Authorization: Bearer shlr_...`).
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    ci_runner_api::handle_poll(&state, headers, body).await
}
