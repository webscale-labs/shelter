use std::sync::Arc;

use shelter_proto::pb;
use treat::axum::extract::State;

use crate::AppState;
use crate::server::api;
use crate::server::api::Proto;

/// `GET /api/shelter/v1/info`: the protocol versions, capabilities, and limits of the server.
pub async fn handler(State(state): State<Arc<AppState>>) -> Proto<pb::ServerInfo> {
    api::info(&state.registry)
}
