//! Browser sessions are separate from the CLI's device tokens.

use chrono::{DateTime, Utc};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::{FailureStatus, RequestContext, ResponseHeaders};
use treat_auth::SessionKey;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::tokens::from_seconds;

#[treat::schema]
pub struct BrowserSessionSummary {
    /// The hashed session handle used for revocation, not the cookie credential.
    pub key: String,
    pub current: bool,
    pub user_agent: Option<String>,
    pub signed_in: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
}

#[treat::rpc]
pub async fn browser_sessions(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<Vec<BrowserSessionSummary>> {
    let viewer = &signed_in.0.0;
    let mut sessions: Vec<_> = state
        .auth
        .sessions(viewer.user())
        .await?
        .into_iter()
        .map(|session| BrowserSessionSummary {
            key: session.key.to_string(),
            current: session.is_current(viewer),
            user_agent: session.user_agent,
            signed_in: from_seconds(session.signed_in),
            last_seen: from_seconds(session.last_use),
        })
        .collect();
    sessions.sort_by_key(|session| {
        std::cmp::Reverse((session.current, session.last_seen, session.signed_in))
    });
    Ok(sessions)
}

#[treat::schema]
pub struct BrowserSessionForm {
    pub session_key: String,
}

#[treat::rpc(browser)]
pub async fn sign_out_browser_session(
    state: &AppState,
    request: &RequestContext,
    response: &ResponseHeaders,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<BrowserSessionForm>,
) -> ActionResult<()> {
    let target: SessionKey = form.into_inner().session_key.parse().map_err(|_| {
        treat::Error::public("Invalid browser session key").with_status(FailureStatus::BAD_REQUEST)
    })?;
    let viewer = &signed_in.0.0;
    let user = viewer.user();
    let current = state
        .auth
        .sessions(user)
        .await?
        .into_iter()
        .any(|session| session.key == target && session.is_current(viewer));
    if current {
        state.auth.sign_out(request, response).await?;
        return Err(treat::redirect_local(treat::href!("/sign-in")).into());
    }
    state.auth.revoke(user, &target).await?;
    let settings = treat::href!("/settings");
    Err(treat::redirect_local(format!("{}#browser-sessions", settings.as_str())).into())
}
