use std::sync::Arc;

use futures::StreamExt as _;
use treat::axum::extract::{Query, State};
use treat::axum::response::Response;
use treat::extract::Extract;
use treat::stream::{Sse, StreamEvent};

use crate::AppState;
use crate::server::{auth::SignedIn, ci_scratch};

#[derive(serde::Deserialize)]
pub struct ScratchTarget {
    path: String,
    id: i64,
}

pub async fn handler(
    sse: Sse,
    signed_in: Extract<SignedIn>,
    State(state): State<Arc<AppState>>,
    Query(target): Query<ScratchTarget>,
) -> treat::Result<Response> {
    let events = ci_scratch::follow(&state, signed_in.user(), &target.path, target.id).await?;
    Ok(sse.respond(events.map(|event| Ok(StreamEvent::new(event)))))
}
