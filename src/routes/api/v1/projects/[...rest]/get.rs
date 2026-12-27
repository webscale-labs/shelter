use std::sync::Arc;

use treat::axum::extract::Query;
use treat::axum::extract::State;
use treat::axum::extract::ws::WebSocketUpgrade;
use treat::axum::extract::ws::rejection::WebSocketUpgradeRejection;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api::QueryPairs;
use crate::server::auth::RestOrDebugReader;
use crate::server::error::ApiError;
use crate::server::rest;

/// The REST API's project reads, for a browser session, a bearer token, an API token as HTTP Basic
/// password, or a job-scoped `shld_` debug token on `ci/jobs/{job_id}/...` (including TTY WS).
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<RestOrDebugReader>,
    params: super::Params,
    Query(query): Query<QueryPairs>,
    headers: HeaderMap,
    ws: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if ws.is_ok() && !caller.0.may_upgrade {
        return rest::error_response(ApiError::forbidden(
            "A page of another site can't open a terminal",
        ));
    }
    rest::project_get_with_debug(
        &state,
        caller.0.caller.as_ref(),
        &params.rest,
        &query,
        &headers,
        ws.ok(),
    )
    .await
}
