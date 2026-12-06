use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::error::ApiResult;

/// `GET /api/shelter/v1/projects/{owner}/{name}[/{endpoint}]`: project info, the view, the
/// operation log, objects, and clone snapshots.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    api::project_get(&state.registry, &params.rest.join("/"), &query, &headers).await
}
