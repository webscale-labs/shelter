use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::signing_keys;

/// `GET /api/v1/user/signing-keys`: the caller's SSH signing keys, for a browser session or a
/// bearer token.
pub async fn handler(State(state): State<Arc<AppState>>, caller: Extract<ApiCaller>) -> Response {
    signing_keys::rest_list(&state, caller.0.0.user()).await
}
