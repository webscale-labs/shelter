use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::collaborators;

/// Accepts or declines the caller's project invite `id` with a JSON body `{"accept": bool}`, for a
/// browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    params: super::Params,
    body: Body,
) -> Response {
    collaborators::rest_answer(&state, caller.user(), &params.id, body).await
}
