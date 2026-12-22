use std::sync::Arc;

use shelter_proto::pb;
use treat::axum::extract::State;
use treat::extract::Extract;

use crate::AppState;
use crate::server::api;
use crate::server::api::Proto;
use crate::server::auth::ProtocolReader;

/// The protocol versions, capabilities, and limits of the server. Visitors read it too,
/// as a clone of a public project starts with it; wrong credentials are refused.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    _caller: Extract<ProtocolReader>,
) -> Proto<pb::ServerInfo> {
    api::info(&state.registry)
}
