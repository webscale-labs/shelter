use std::sync::Arc;

use futures::StreamExt as _;
use treat::axum::extract::{Query, State};
use treat::axum::response::Response;
use treat::extract::Extract;
use treat::stream::Sse;

use crate::AppState;
use crate::server::{auth::SignedIn, ci};

#[derive(serde::Deserialize)]
pub struct CheckTarget {
    path: String,
    number: i64,
    commit: String,
}

pub async fn handler(
    sse: Sse,
    _signed_in: Extract<SignedIn>,
    State(state): State<Arc<AppState>>,
    Query(target): Query<CheckTarget>,
) -> treat::Result<Response> {
    let events = ci::follow(&state, &target.path, target.number, &target.commit).await?;
    Ok(sse.respond(events.map(Ok)))
}
