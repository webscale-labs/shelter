use std::sync::Arc;

use shelter_proto::pb;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::Proto;
use crate::server::api::QueryPairs;
use crate::server::auth::ProtocolCaller;
use crate::server::error::ApiResult;

/// `GET /api/shelter/v1/projects?prefix=P&after=A&limit=N`: one page of the projects, sorted by
/// path. Needs an authenticated caller.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    _caller: Extract<ProtocolCaller>,
    Query(query): Query<QueryPairs>,
) -> ApiResult<Proto<pb::ProjectList>> {
    api::list_projects(&state.registry, &query).await
}
