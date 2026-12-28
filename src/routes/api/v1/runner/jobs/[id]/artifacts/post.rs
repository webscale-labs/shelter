use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::Answer;
use crate::server::ci_runner_files;

/// Ingests, validates, and host-signs a trunk job's NAR export tar bundle.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Answer {
    ci_runner_files::handle_artifacts(&state, headers, &params.id, body).await
}
