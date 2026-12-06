use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::auth::ProtocolCaller;
use crate::server::error::ApiResult;

/// `DELETE /api/shelter/v1/projects/{path}[?project_id=HEX]`: deletes a project with its history.
/// Needs a caller who maintains the project.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ProtocolCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
) -> ApiResult<Response> {
    let caller = caller.0.0;
    api::project_delete(&state, &params.rest.join("/"), &query, &caller).await
}
