//! The limit on what visitors without an account make the server do. It is apart from the limits
//! of everyone else, so a crawler slows down only other visitors.

use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt as _;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use treat::axum::body::{Body, HttpBody as _};
use treat::axum::http::{HeaderValue, StatusCode, header};
use treat::axum::response::Response;

use crate::server::error::{ApiError, ApiResult};
use crate::server::typeid::UserId;

/// How long a visitor's request waits for others to end.
const WAIT: Duration = Duration::from_secs(2);

/// The code of a refusal by the limit, which answers with [`RETRY_AFTER`].
pub const BUSY: &str = "visitors_busy";

/// The `Retry-After` of [`BUSY`], in seconds.
pub const RETRY_AFTER: HeaderValue = HeaderValue::from_static("10");

/// Takes a permit of `limit` for a visitor; `503 visitors_busy` when none is free soon. A `user`
/// needs none.
pub async fn admit(
    limit: &Arc<Semaphore>,
    user: Option<&UserId>,
) -> ApiResult<Option<OwnedSemaphorePermit>> {
    if user.is_some() {
        return Ok(None);
    }
    match tokio::time::timeout(WAIT, limit.clone().acquire_owned()).await {
        Ok(Ok(permit)) => Ok(Some(permit)),
        Ok(Err(_)) | Err(_) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            BUSY,
            "too many visitors are reading at once; sign in, or try again soon",
        )),
    }
}

/// `response`, which keeps `permit` until its body is sent or dropped.
pub fn hold(response: Response, permit: Option<OwnedSemaphorePermit>) -> Response {
    let Some(permit) = permit else {
        return response;
    };
    let (mut parts, body) = response.into_parts();
    // A stream has no length of its own.
    if let Some(length) = body.size_hint().exact() {
        parts
            .headers
            .entry(header::CONTENT_LENGTH)
            .or_insert(length.into());
    }
    let body = body.into_data_stream().map(move |chunk| {
        let _held = &permit;
        chunk
    });
    Response::from_parts(parts, Body::from_stream(body))
}
