//! `POST /api/device/code`: the device code step of RFC 8628 for `shl auth login`. The CLI posts
//! its `client_id` and `scope` urlencoded, and gets the device code, the user code, and the
//! verification URIs as JSON with `Cache-Control: no-store`. A machine client calls it, so it runs
//! no cross-site check and reads no cookie.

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
    state.auth.device().authorize(&context, &body).await
}
