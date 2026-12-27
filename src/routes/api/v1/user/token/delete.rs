use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::tokens;

/// Revokes the bearer token of the request, if `shl auth login` made it.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    headers: HeaderMap,
) -> Response {
    tokens::rest_end(&state, caller.user(), &headers).await
}
