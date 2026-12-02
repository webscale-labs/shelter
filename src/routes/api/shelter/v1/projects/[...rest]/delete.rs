use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::error::ApiResult;

/// `DELETE /api/shelter/v1/projects/{path}[?project_id=HEX]`: deletes a project with its history.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
) -> ApiResult<Response> {
    api::project_delete(&state, &params.rest.join("/"), &query).await
}
