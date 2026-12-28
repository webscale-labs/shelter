use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::{self, Answer};

/// Streams the deterministic `.tar.gz` commit checkout for a leased CI job.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
) -> Answer {
    ci_runner_api::handle_source(&state, headers, &params.id).await
}
