use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::http::Method;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::auth::ApiCaller;
use crate::server::rest;

/// The REST API's project edits with a JSON body, for a browser session or a bearer token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<ApiCaller>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    body: Body,
) -> Response {
    rest::project_write(
        &state,
        caller.user(),
        Method::PATCH,
        &params.rest,
        &query,
        body,
    )
    .await
}
