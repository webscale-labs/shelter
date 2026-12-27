//! `POST /api/device/token`: the token step of RFC 8628. The CLI polls with its `grant_type`,
//! `device_code`, and `client_id` urlencoded; an approved device code gives its API token one
//! time, and each other poll an RFC 8628 error, each with `Cache-Control: no-store`. A machine
//! client calls it, so it runs no cross-site check and reads no cookie.

use std::sync::Arc;

use treat::axum::body::Body;
use treat::axum::extract::State;
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Context;

use crate::AppState;
use crate::server::visitors;

pub async fn handler(State(state): State<Arc<AppState>>, context: Context, body: Body) -> Response {
    match visitors::read_form(&state, body).await {
        Ok(form) => state.auth.device().token(&context, &form.bytes).await,
        Err(err) => err.into_response(),
    }
}
