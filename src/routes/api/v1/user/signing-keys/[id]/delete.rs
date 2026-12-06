use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::signing_keys;

/// `DELETE /api/v1/user/signing-keys/{id}`: removes the caller's SSH signing key `id`, for a
/// browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    params: super::Params,
) -> Response {
    signing_keys::rest_delete(&state, caller.0.0.user(), &params.id).await
}
