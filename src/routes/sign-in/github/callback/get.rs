//! Native `GET /sign-in/github/callback` route for GitHub OAuth2.

use std::sync::Arc;

use treat::axum::extract::{Query, State};
use treat::axum::response::Response;
use treat::extract::Context;
use treat_auth::Callback;

use crate::AppState;

pub async fn handler(
    State(state): State<Arc<AppState>>,
    context: Context,
    Query(query): Query<Callback>,
) -> Response {
    crate::server::auth::github_callback(&state, &context, &query).await
}
