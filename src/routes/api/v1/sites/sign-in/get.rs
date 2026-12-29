use std::sync::Arc;

use treat::axum::extract::{Query, State};
use treat::axum::http::HeaderMap;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::Visitor;
use crate::server::site_access::{self, SignIn};

/// Lets the browser that a hosted site sent here open it, if its user may.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    visitor: Extract<Visitor>,
    headers: HeaderMap,
    Query(asked): Query<SignIn>,
) -> Response {
    site_access::sign_in(&state, visitor.id(), &headers, &asked).await
}
