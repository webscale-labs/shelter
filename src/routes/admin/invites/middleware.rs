//! Route middleware for `/admin/invites`: requires a signed-in server admin.

use treat::axum::extract::Request;
use treat::axum::middleware::Next;
use treat::axum::response::Response;
use treat::extract::Extract;

use crate::server::auth::Admin;

treat::route_middleware! { require_admin }

pub async fn require_admin(_admin: Extract<Admin>, request: Request, next: Next) -> Response {
    next.run(request).await
}
