//! `POST /api/device/code`: the device code step of RFC 8628 for `shl auth login`. The CLI posts
//! its `client_id` and `scope` urlencoded, and gets the device code, the user code, and the
//! verification URIs as JSON with `Cache-Control: no-store`. A machine client calls it, so it runs
//! no cross-site check and reads no cookie.

use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Context;

use crate::AppState;
use crate::server::visitors;

pub async fn handler(State(state): State<Arc<AppState>>, context: Context, body: Body) -> Response {
    match visitors::read_form(&state, body).await {
        Ok(form) => state.auth.device().authorize(&context, &form.bytes).await,
        Err(err) => err.into_response(),
    }
}
