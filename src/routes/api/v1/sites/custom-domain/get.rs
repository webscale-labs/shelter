use std::sync::Arc;

use serde::Deserialize;
use treat::axum::extract::{Query, State};
use treat::axum::http::StatusCode;

use crate::AppState;
use crate::server::error::ApiResult;
use crate::server::site_domains;

#[derive(Deserialize)]
pub struct Asked {
    domain: String,
}

/// Tells a reverse proxy whether to get a certificate for a name: `200` if it is the custom domain of a
/// site, whoever may open that, else `404`. The hosts below the hosting domains get `404` too, as they
/// have wildcard certificates.
pub async fn handler(
    State(state): State<Arc<AppState>>,
    Query(asked): Query<Asked>,
) -> ApiResult<StatusCode> {
    let known = site_domains::is_custom(&state, &asked.domain).await?;
    Ok(if known {
        StatusCode::OK
    } else {
        StatusCode::NOT_FOUND
    })
}
