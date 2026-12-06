use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::QueryPairs;
use crate::server::auth::MaybeApiCaller;
use crate::server::error::ApiResult;

/// `POST /api/shelter/v1/projects/{owner}/{name}[/{endpoint}]`: project creation, fetch, `has`,
/// pack uploads, and push. Anonymous without an `Authorization` header; with one, it must
/// authenticate.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<MaybeApiCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    body: Body,
) -> ApiResult<Response> {
    let caller = caller.0.into_user();
    api::project_post(&state, &params.rest.join("/"), query, body, caller).await
}
