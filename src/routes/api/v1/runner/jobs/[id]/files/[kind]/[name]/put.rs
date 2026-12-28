use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::Answer;
use crate::server::ci_runner_files;

/// Takes a file of a leased job: the closure of an effect, a code index, a NAR, or a state file.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Answer {
    ci_runner_files::handle_put_file(
        &state,
        headers,
        &params.id,
        &params.kind,
        &params.name,
        body,
    )
    .await
}
