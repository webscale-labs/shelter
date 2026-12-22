//! Route middleware of the project pages: the read-only Git Smart HTTP adapter, whose paths
//! (`/{owner}/{name}.git/info/refs`, `/{owner}/{name}/git-upload-pack`, …) fall under the project
//! catch-all page, and the redirects from the pages of a subproject to those of its parent.

use std::sync::Arc;

use treat::axum::extract::{Request, State};
use treat::axum::http::Method;
use treat::axum::middleware::Next;
use treat::axum::response::Response;
use treat::extract::Context;

use crate::AppState;
use crate::server::{git_http, subprojects};

treat::route_middleware! { git_smart_http, subproject_pages }

pub async fn git_smart_http(
    State(state): State<Arc<AppState>>,
    context: Context,
    request: Request,
    next: Next,
) -> Response {
    git_http::serve(&state, &context, request, next).await
}

/// Redirects a page of a subproject that only its parent shows ([`subprojects::page_redirect`]).
pub async fn subproject_pages(request: Request, next: Next) -> treat::Result<Response> {
    if matches!(*request.method(), Method::GET | Method::HEAD)
        && let Some(location) = subprojects::page_redirect(request.uri())?
    {
        return Err(treat::redirect_local(location));
    }
    Ok(next.run(request).await)
}
