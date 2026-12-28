use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::{self, Answer};

/// Extends a running job lease and returns whether the job was cancelled.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Answer {
    ci_runner_api::handle_heartbeat(&state, headers, &params.id, body).await
}
