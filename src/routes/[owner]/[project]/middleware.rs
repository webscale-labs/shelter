//! Route middleware of the project pages: the read-only Git Smart HTTP adapter, whose paths
//! (`/{owner}/{name}.git/info/refs`, `/{owner}/{name}/git-upload-pack`, …) fall under the project
//! catch-all page.

use std::sync::Arc;

use treat::axum::extract::{Request, State};
use treat::axum::middleware::Next;
use treat::axum::response::Response;
use treat::extract::Context;

use crate::AppState;
use crate::server::git_http;

treat::route_middleware! { git_smart_http }

pub async fn git_smart_http(
    State(state): State<Arc<AppState>>,
    context: Context,
    request: Request,
    next: Next,
) -> Response {
    git_http::serve(&state, &context, request, next).await
}
