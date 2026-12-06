use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::auth::ProtocolCaller;
use crate::server::error::ApiResult;

/// `PATCH /api/shelter/v1/projects/{path}`: edits the description or default bookmark of a project, or
/// moves it to another path. Needs a caller who maintains the project.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ProtocolCaller>,
    params: super::Params,
    body: Body,
) -> ApiResult<Response> {
    let caller = caller.0.0;
    api::project_patch(&state, &params.rest.join("/"), body, &caller).await
}
