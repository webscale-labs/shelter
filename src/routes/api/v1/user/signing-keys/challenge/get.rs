use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::signing_keys;

/// What the caller signs with a signing key before adding it.
pub async fn handler(State(state): State<Arc<AppState>>, caller: Extract<ApiCaller>) -> Response {
    signing_keys::rest_challenge(&state, caller.user())
}
