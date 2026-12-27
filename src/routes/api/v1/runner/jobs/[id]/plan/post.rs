use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::ci_runner_api;

/// Says what a leased job builds of the manifest that its runner evaluated.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Response {
    ci_runner_api::handle_plan(&state, headers, &params.id, body).await
}
