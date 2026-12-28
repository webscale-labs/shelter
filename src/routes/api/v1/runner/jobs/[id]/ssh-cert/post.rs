use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;

use crate::AppState;
use crate::server::ci_runner_api::{self, Answer};

/// Signs one short-lived OpenSSH user certificate for an active leased effect job.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    params: super::Params,
    body: Body,
) -> Answer {
    ci_runner_api::handle_ssh_cert(&state, headers, &params.id, body).await
}
