//! The device authorization grant of RFC 8628 (`treat-auth`'s `device` feature) for `shl`.
//!
//! `shl auth login` posts to the native routes `/api/device/code` (device code step) and
//! `/api/device/token` (token step), and shows the user code. The signed-in user opens the
//! verification page [`VERIFICATION_PATH`] with a fresh session, whose route middleware counts
//! the entry of a user code (`Devices::enter`) before the render reads it through
//! [`pending_device`], and approves or denies it with [`approve_device`] or [`deny_device`]. An
//! approval gives the CLI's next poll one ordinary API token of the user (named after
//! [`CLIENT_NAME`]), which `ApiCaller` and the protocol caller accept like a token of
//! `create_api_token`: Shelter's guards read no scopes.

use chrono::{DateTime, Utc};
use treat::RequestContext;
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat_auth::{DeviceClient, PendingDevice};

use crate::AppState;
use crate::server::auth::SignedIn;

/// The client ID of the Shelter CLI.
pub const CLIENT_ID: &str = "shl";
/// The display name of the Shelter CLI: the verification page shows it, and the API token of an
/// approval takes it as its name.
pub const CLIENT_NAME: &str = "Shelter CLI";
/// The one scope of the CLI. Tokens are not limited by scope: it only names the access.
pub const SCOPE: &str = "api";
/// The local path of the verification page.
pub const VERIFICATION_PATH: &str = "/device";

/// The device client of the Shelter CLI, which `build_auth` registers.
pub fn client() -> DeviceClient {
    DeviceClient::new(CLIENT_ID, CLIENT_NAME, [SCOPE])
}

/// What the verification page shows of a pending device authorization.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct PendingDeviceView {
    pub client_name: String,
    pub scopes: Vec<String>,
    /// The user code as `XXXX-XXXX`.
    pub user_code: String,
    pub expires_at: DateTime<Utc>,
}

impl From<PendingDevice> for PendingDeviceView {
    fn from(pending: PendingDevice) -> Self {
        Self {
            client_name: pending.client_name,
            scopes: pending.scopes,
            user_code: pending.user_code,
            expires_at: i64::try_from(pending.expires)
                .ok()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                .unwrap_or_default(),
        }
    }
}

/// The user code of an approval or a denial.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct DeviceCodeForm {
    #[check(min_length(1))]
    pub user_code: String,
}

/// Tells whether the signed-in user's session is fresh enough to approve a device. A stale one
/// signs in again first; the verification page asks for that instead of failing.
#[treat::rpc]
pub async fn device_session_fresh(signed_in: Extract<SignedIn>) -> bool {
    signed_in.0.0.is_fresh()
}

/// The pending device authorization of `user_code`, or `None` for a code that is wrong, used,
/// decided, or expired. It counts nothing: the route middleware of `/device` counted the entry
/// before the render, so only that render calls it (not a browser function). A session that is
/// not fresh fails with `reauth-required`.
#[treat::rpc]
pub async fn pending_device(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    user_code: String,
) -> treat::Result<Option<PendingDeviceView>> {
    let pending = state
        .auth
        .device()
        .request(&signed_in.0.0, &user_code)
        .await?;
    Ok(pending.map(PendingDeviceView::from))
}

/// Approves the device authorization of the form's user code, then shows the approval on
/// `/device`. A wrong, used, decided, or expired code fails with `user-code-failed`, a stale
/// session with `reauth-required`.
#[treat::rpc(browser)]
pub async fn approve_device(
    state: &AppState,
    request: &RequestContext,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<DeviceCodeForm>,
) -> ActionResult<()> {
    state
        .auth
        .device()
        .approve(request, &signed_in.0.0, &form.into_inner().user_code)
        .await?;
    Err(treat::redirect_local(format!("{VERIFICATION_PATH}?decision=approved")).into())
}

/// Denies the device authorization of the form's user code, then shows the denial on
/// `/device`. Its failures are those of [`approve_device`].
#[treat::rpc(browser)]
pub async fn deny_device(
    state: &AppState,
    request: &RequestContext,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<DeviceCodeForm>,
) -> ActionResult<()> {
    state
        .auth
        .device()
        .deny(request, &signed_in.0.0, &form.into_inner().user_code)
        .await?;
    Err(treat::redirect_local(format!("{VERIFICATION_PATH}?decision=denied")).into())
}
