use std::sync::Arc;

use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::ApiCaller;
use crate::server::collaborators;

/// The caller's open project invites, for a browser session or a bearer token.
pub async fn handler(State(state): State<Arc<AppState>>, caller: Extract<ApiCaller>) -> Response {
    collaborators::rest_invites(&state, caller.user()).await
}
