//! Route middleware of the device verification page `/device`.
//!
//! A signed-out visitor goes to `/sign-in` with a `next` back to `/device` and its user code. A
//! `GET` or `HEAD` of a signed-in user with a fresh session and a `user_code` counts the entry
//! once, before the render (`Devices::enter`): a throttled entry fails with `rate-limited` and
//! `Retry-After`. A stale session skips the count; the page then asks the user to sign in again
//! (`device_session_fresh`) and reads no code.

use std::sync::Arc;

use treat::axum::extract::{Query, Request, State};
use treat::axum::http::Method;
use treat::axum::middleware::Next;
use treat::axum::response::Response;
use treat::extract::{Context, Extract};

use crate::AppState;
use crate::server::auth::Visitor;
use crate::server::device::verification_path;

treat::route_middleware! { device_entry }

/// The query of the verification page: the user code of the entry form or of the complete
/// verification URI.
#[derive(serde::Deserialize)]
pub struct EntryQuery {
    user_code: Option<String>,
}

pub async fn device_entry(
    State(state): State<Arc<AppState>>,
    context: Context,
    Extract(visitor, ..): Extract<Visitor>,
    Query(query): Query<EntryQuery>,
    request: Request,
    next: Next,
) -> treat::Result<Response> {
    let user_code = query
        .user_code
        .as_deref()
        .map(str::trim)
        .filter(|code| !code.is_empty());
    let Some(session) = visitor.0.0.as_ref() else {
        return Err(treat::redirect_local(sign_in_location(user_code)));
    };
    let entry = matches!(*request.method(), Method::GET | Method::HEAD);
    if entry && user_code.is_some() && session.is_fresh() {
        state.auth.device().enter(&context, session).await?;
    }
    Ok(next.run(request).await)
}

/// `/sign-in` with a `next` back to the verification page and the user code `user_code`. The
/// code keeps only ASCII letters, digits, and `-` (a user code is `XXXX-XXXX`), so the `next`
/// value needs no more escaping than its `/`, `?`, and `=`.
fn sign_in_location(user_code: Option<&str>) -> String {
    let mut next = String::from(verification_path());
    if let Some(code) = user_code {
        let code: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(16)
            .collect();
        if !code.is_empty() {
            next.push_str("?user_code=");
            next.push_str(&code);
        }
    }
    let next = next
        .replace('/', "%2F")
        .replace('?', "%3F")
        .replace('=', "%3D");
    format!("{}?next={next}", treat::href!("/sign-in").as_str())
}

#[cfg(test)]
mod tests {
    use super::sign_in_location;

    #[test]
    fn sign_in_location_keeps_the_user_code() {
        assert_eq!(sign_in_location(None), "/sign-in?next=%2Fdevice");
        assert_eq!(
            sign_in_location(Some("bcdf-ghjk")),
            "/sign-in?next=%2Fdevice%3Fuser_code%3Dbcdf-ghjk"
        );
        assert_eq!(
            sign_in_location(Some("<x>&y")),
            "/sign-in?next=%2Fdevice%3Fuser_code%3Dxy"
        );
    }
}
