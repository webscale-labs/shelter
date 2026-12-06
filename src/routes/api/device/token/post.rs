//! `POST /api/device/token`: the token step of RFC 8628. The CLI polls with its `grant_type`,
//! `device_code`, and `client_id` urlencoded; an approved device code gives its API token one
//! time, and each other poll an RFC 8628 error, each with `Cache-Control: no-store`. A machine
//! client calls it, so it runs no cross-site check and reads no cookie.

use std::sync::Arc;

use treat::axum::body::Bytes;
use treat::axum::extract::State;
use treat::axum::response::Response;
use treat::extract::Context;

use crate::AppState;

pub async fn handler(
    State(state): State<Arc<AppState>>,
    context: Context,
    body: Bytes,
) -> Response {
    state.auth.device().token(&context, &body).await
}
