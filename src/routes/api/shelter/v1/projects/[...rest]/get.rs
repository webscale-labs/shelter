use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::auth::ProtocolReader;
use crate::server::error::ApiResult;

/// Project info, the view, the operation log, objects, and clone snapshots. Visitors
/// read those of public projects.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ProtocolReader>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    api::project_get(
        &state,
        &params.rest.join("/"),
        &query,
        &headers,
        caller.0.0.as_ref(),
    )
    .await
}
