use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ReadCaller;
use crate::server::server_signing;

/// The public keys this server signs commits with, as an `allowed_signers` file.
pub async fn handler(State(state): State<Arc<AppState>>, _caller: Extract<ReadCaller>) -> Response {
    server_signing::rest_allowed_signers(&state).await
}
