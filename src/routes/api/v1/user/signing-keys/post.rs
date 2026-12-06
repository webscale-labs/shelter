use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::signing_keys;

/// `POST /api/v1/user/signing-keys`: registers an SSH signing key for the caller, from a JSON
/// body `{"title"?, "public_key"}`, for a browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    body: Body,
) -> Response {
    signing_keys::rest_add(&state, caller.0.0.user(), body).await
}
