use std::sync::Arc;

use shelter_proto::pb;
use treat::axum::extract::State;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::Proto;
use crate::server::auth::ProtocolCaller;

/// `GET /api/shelter/v1/info`: the protocol versions, capabilities, and limits of the server.
/// Needs an authenticated caller, like every protocol request.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    _caller: Extract<ProtocolCaller>,
) -> Proto<pb::ServerInfo> {
    api::info(&state.registry)
}
