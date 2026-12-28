use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::Answer;
use crate::server::ci_runner_files;

/// Gives a leased job the closure or a state file of its effect.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
) -> Answer {
    ci_runner_files::handle_get_file(&state, headers, &params.id, &params.kind, &params.name).await
}
