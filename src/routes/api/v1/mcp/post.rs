use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::auth::RestOrDebugCaller;
use crate::server::mcp;
use crate::server::rest::{MAX_DEBUG_JSON_BODY, error_response};

/// Hosted Streamable HTTP MCP endpoint (`/api/v1/mcp`), accepting either a Shelter user API
/// token/session or a job-scoped `shld_` debug token.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    caller: Extract<RestOrDebugCaller>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let bytes = match api::read_body(body, MAX_DEBUG_JSON_BODY).await {
        Ok(b) => b,
        Err(err) => return error_response(err),
    };
    let version = headers.get("mcp-protocol-version");
    let version = version.map(|version| version.to_str().unwrap_or_default());
    mcp::handle_post(&state, &caller.0.0, version, &bytes).await
}
