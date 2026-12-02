use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api;
use crate::server::error::ApiResult;

/// `PATCH /api/shelter/v1/projects/{path}`: edits the description or default bookmark of a project, or
/// moves it to another path.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    params: super::Params,
    body: Body,
) -> ApiResult<Response> {
    api::project_patch(&state, &params.rest.join("/"), body).await
}
