use std::sync::Arc;

use futures::StreamExt as _;
use treat::IntoError as _;
use treat::axum::extract::{Query, State};
use treat::axum::response::Response;
use treat::extract::Extract;
use treat::stream::Sse;

use crate::AppState;
use crate::server::{access, auth::SignedIn, ci, error::ApiError};

#[derive(serde::Deserialize)]
pub struct CheckTarget {
    path: String,
    number: i64,
    commit: String,
}

pub async fn handler(
    sse: Sse,
    signed_in: Extract<SignedIn>,
    State(state): State<Arc<AppState>>,
    Query(target): Query<CheckTarget>,
) -> treat::Result<Response> {
    let user = &signed_in.user().id;
    let project = access::readable(&state.db, user, &target.path)
        .await
        .map_err(ApiError::into_error)?;
    let events = ci::follow(&state, user, &project.id, target.number, &target.commit).await?;
    Ok(sse.respond(events.map(Ok)))
}
