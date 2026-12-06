use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::rest;

/// `PUT /api/v1/projects/{owner}/{name}/{resource}`: the REST API's project writes that set a
/// resource with a JSON body, for a browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    params: super::Params,
    body: Body,
) -> Response {
    rest::project_put(&state, caller.0.0.user(), &params.rest, body).await
}
