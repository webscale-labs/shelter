use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::error::ApiResult;

/// `POST /api/shelter/v1/projects/{path}[/-/{endpoint}]`: project creation, fetch, `has`, pack uploads,
/// and push.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    body: Body,
) -> ApiResult<Response> {
    api::project_post(&state, &params.rest.join("/"), query, body).await
}
