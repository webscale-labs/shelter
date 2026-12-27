use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::signing_keys;

/// Registers an SSH signing key for the caller from a JSON body
/// `{"title"?, "challenge", "signature"}`, for a fresh browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    body: Body,
) -> Response {
    signing_keys::rest_add(&state, &caller, body).await
}
