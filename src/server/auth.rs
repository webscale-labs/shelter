//! GitHub OAuth2 authentication, `treat-auth` sessions, guards, and admin invites.
//!
//! Shelter uses `treat-auth` with:
//! - GitHub OAuth2 (`Provider::oauth2`) requesting `read:user` and `user:email`
//! - `ServerSessions` backed by `SqlStore` on Shelter's shared SQLite pool
//! - Invite-only sign-up enforced by [`ShelterUsers::allow`] against
//!   `SHELTER_ADMIN_GITHUB_LOGINS` and the SeaORM `server_invites` table
//! - Automatic GitHub profile & email syncing (with `{id}+{login}@users.noreply.github.com`
//!   fallback) in the OAuth callback

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    FromQueryResult, IntoActiveModel, JoinType, QueryFilter, QueryOrder, QuerySelect,
    RelationTrait, TransactionTrait,
};
use serde::Deserialize;
use sha2::Digest as _;
use treat::axum::http::{HeaderMap, header};
use treat::axum::response::Response;
use treat::extract::{Extract, FromRequestContext, FromTreatRequest, Guard, Run};
use treat::form::{ActionResult, ValidatedForm};
use treat::{FailureStatus, RequestContext, ResponseHeaders};
use treat_auth::{
    Action, ApiTokenKey, Auth, AuthStore as _, Bearer, BuildError, Callback, Caller, ClientAddress,
    Decision, Event, Identity, Mail, Mailer, MaybeSignedIn, NativeResponse, NewUser, Provider,
    ServerSessions, Session, SignedOut, SqlStore, Users, codes,
};

use crate::AppState;
use crate::server::entities::{server_invite, user};
use crate::server::typeid::{ServerInviteId, UserId};

/// Name of the GitHub OAuth2 provider registered with `treat-auth`.
pub const GITHUB_PROVIDER: &str = "github";

/// Callback path for GitHub OAuth2.
pub const GITHUB_CALLBACK_PATH: &str = "/sign-in/github/callback";

/// Endpoints for GitHub OAuth2 and the GitHub REST API (overridable in tests).
#[derive(Clone, Debug)]
pub struct GitHubEndpoints {
    pub authorization_url: String,
    pub token_url: String,
    pub api_base: String,
}

impl Default for GitHubEndpoints {
    fn default() -> Self {
        Self {
            authorization_url: "https://github.com/login/oauth/authorize".to_owned(),
            token_url: "https://github.com/login/oauth/access_token".to_owned(),
            api_base: "https://api.github.com".to_owned(),
        }
    }
}

impl GitHubEndpoints {
    /// The endpoints the server signs in with: github.com, or, in a debug build only, the mock
    /// GitHub at the base URL `SHELTER_DEV_GITHUB_URL` (for visual checks, see
    /// `agent-docs/visual-checks.md`). Release builds ignore the variable.
    pub fn from_env() -> Self {
        #[cfg(debug_assertions)]
        if let Ok(base) = std::env::var("SHELTER_DEV_GITHUB_URL") {
            tracing::warn!(%base, "signing in through the mock GitHub of SHELTER_DEV_GITHUB_URL");
            return Self {
                authorization_url: format!("{base}/login/oauth/authorize"),
                token_url: format!("{base}/login/oauth/access_token"),
                api_base: base,
            };
        }
        Self::default()
    }
}

/// Configuration for building Shelter's [`Auth`] service.
#[derive(Clone, Debug)]
pub struct AuthConfig {
    pub origin: String,
    pub auth_key: Vec<u8>,
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub admin_github_logins: BTreeSet<String>,
    pub github_endpoints: GitHubEndpoints,
}

/// Normalizes a GitHub username (`login`): trims whitespace, strips a leading `@`, and lowercases.
pub fn normalize_github_login(raw: &str) -> String {
    raw.trim().trim_start_matches('@').to_ascii_lowercase()
}

/// Parses a comma-separated list of GitHub usernames into a normalized set.
pub fn parse_github_logins(raw: &str) -> BTreeSet<String> {
    raw.split(',')
        .map(normalize_github_login)
        .filter(|login| !login.is_empty())
        .collect()
}

/// Builds the `reqwest::Client` used by `treat-auth` and GitHub profile lookups.
pub fn build_http_client() -> Result<treat_auth::reqwest::Client, treat_auth::reqwest::Error> {
    treat_auth::reqwest::Client::builder()
        .user_agent(concat!("shelter-server/", env!("CARGO_PKG_VERSION")))
        .build()
}

/// Shelter's [`Users`] implementation backed by SeaORM `users` and `server_invites`.
#[derive(Clone)]
pub struct ShelterUsers {
    db: DatabaseConnection,
    http: treat_auth::reqwest::Client,
    github_api_base: String,
    admin_github_logins: Arc<BTreeSet<String>>,
}

impl ShelterUsers {
    pub fn new(
        db: DatabaseConnection,
        http: treat_auth::reqwest::Client,
        github_api_base: String,
        admin_github_logins: Arc<BTreeSet<String>>,
    ) -> Self {
        Self {
            db,
            http,
            github_api_base: github_api_base.trim_end_matches('/').to_owned(),
            admin_github_logins,
        }
    }

    async fn fetch_github_login_by_id(&self, subject: &str) -> treat::Result<Option<String>> {
        let url = format!("{}/user/{subject}", self.github_api_base);
        let response = self
            .http
            .get(&url)
            .header(
                treat_auth::reqwest::header::ACCEPT,
                "application/vnd.github+json",
            )
            .send()
            .await
            .map_err(|err| {
                treat::Error::internal(format!(
                    "failed to query GitHub user by id: {}",
                    err.without_url()
                ))
            })?;
        if response.status() == treat_auth::reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response.error_for_status().map_err(|err| {
            treat::Error::internal(format!("GitHub user lookup failed: {}", err.without_url()))
        })?;
        let payload: GitHubUserLogin = response.json().await.map_err(|err| {
            treat::Error::internal(format!("invalid GitHub user lookup response: {err}"))
        })?;
        Ok(Some(normalize_github_login(&payload.login)))
    }
}

impl Users for ShelterUsers {
    type User = user::Model;
    type Id = UserId;

    fn id(user: &user::Model) -> UserId {
        user.id.clone()
    }

    async fn load(&self, id: &UserId) -> treat::Result<Option<user::Model>> {
        user::Entity::find_by_id(id.clone())
            .one(&self.db)
            .await
            .map_err(|err| treat::Error::internal(format!("failed to load user: {err}")))
    }

    async fn create(&self, new: NewUser<'_>) -> treat::Result<user::Model> {
        let id = UserId::new();
        let placeholder_username = format!("gh_{id}");
        let placeholder_email = new
            .email
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{id}@users.noreply.github.com"));
        let model = user::ActiveModel {
            id: Set(id),
            display_name: Set("GitHub User".to_owned()),
            username: Set(placeholder_username),
            email: Set(placeholder_email),
            bio: Set(String::new()),
            avatar_url: Set(None),
            is_admin: Set(false),
            created_at: Set(Utc::now()),
            ..Default::default()
        };
        model
            .insert(&self.db)
            .await
            .map_err(|err| treat::Error::internal(format!("failed to create user: {err}")))
    }

    async fn delete(&self, id: &UserId) -> treat::Result<()> {
        user::Entity::delete_by_id(id.clone())
            .exec(&self.db)
            .await
            .map(drop)
            .map_err(|err| treat::Error::internal(format!("failed to delete user: {err}")))
    }

    async fn allow(&self, event: Event<'_, UserId>) -> treat::Result<Decision> {
        match event.action {
            Action::AutoLink => Ok(Decision::Refuse),
            Action::SignUp => {
                let Identity::External {
                    provider, subject, ..
                } = event.identity
                else {
                    return Ok(Decision::Refuse);
                };
                if provider != GITHUB_PROVIDER {
                    return Ok(Decision::Refuse);
                }
                let Some(login) = self.fetch_github_login_by_id(subject).await? else {
                    return Ok(Decision::Refuse);
                };
                if self.admin_github_logins.contains(&login) {
                    return Ok(Decision::Allow);
                }
                let invited = server_invite::Entity::find()
                    .filter(server_invite::Column::GithubLogin.eq(&login))
                    .filter(server_invite::Column::AcceptedAt.is_null())
                    .one(&self.db)
                    .await
                    .map_err(|err| {
                        treat::Error::internal(format!("failed to check server invite: {err}"))
                    })?;
                if invited.is_some() {
                    Ok(Decision::Allow)
                } else {
                    tracing::info!(github_login = %login, "refusing uninvited GitHub sign-up");
                    Ok(Decision::Refuse)
                }
            }
            _ => Ok(Decision::Allow),
        }
    }
}

/// Mailer for `treat-auth` security notices (logged via `tracing`; email delivery is post-MVP).
#[derive(Clone, Copy, Debug, Default)]
struct LoggingMailer;

impl Mailer for LoggingMailer {
    async fn send(&self, mail: Mail) -> treat::Result<()> {
        tracing::info!(?mail, "treat-auth mailer notice (delivery disabled in MVP)");
        Ok(())
    }
}

/// Runtime metadata shared with the GitHub OAuth callback and profile sync.
#[derive(Clone, Debug)]
pub struct AuthRuntime {
    pub http: treat_auth::reqwest::Client,
    pub github_api_base: String,
    pub admin_github_logins: Arc<BTreeSet<String>>,
    pub github_enabled: bool,
    /// The auth store of `treat-auth`, read by [`token_user`] for the API tokens that reach the
    /// server outside a Treat request context (HTTP Basic passwords, Git Smart HTTP).
    pub tokens: SqlStore,
}

/// Builds Shelter's [`Auth`] service and [`AuthRuntime`] from [`AuthConfig`].
pub fn build_auth(
    db: DatabaseConnection,
    pool: treat::assets::sqlx::SqlitePool,
    config: AuthConfig,
) -> Result<(Auth<ShelterUsers>, AuthRuntime), BuildError> {
    let http = build_http_client().expect("default reqwest client builds");
    let admin_logins = Arc::new(config.admin_github_logins);
    let github_api_base = config
        .github_endpoints
        .api_base
        .trim_end_matches('/')
        .to_owned();
    let users = ShelterUsers::new(
        db,
        http.clone(),
        github_api_base.clone(),
        admin_logins.clone(),
    );
    let mut builder = Auth::builder(users, SqlStore::new(pool.clone()))
        .origin(&config.origin)
        .key(&config.auth_key)
        .mailer(LoggingMailer)
        .sessions(ServerSessions::new())
        .on_signed_out(SignedOut::Redirect("/sign-in".to_owned()))
        .client_address(ClientAddress::peer())
        .http_client(http.clone())
        .device_client(crate::server::device::client())
        .device_verification(crate::server::device::VERIFICATION_PATH);

    let github_enabled = if let Some(client_id) = config
        .github_client_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        let user_info_url = format!("{github_api_base}/user");
        let mut provider = Provider::oauth2(
            GITHUB_PROVIDER,
            client_id,
            &config.github_endpoints.authorization_url,
            &config.github_endpoints.token_url,
            &user_info_url,
            "id",
            GITHUB_CALLBACK_PATH,
        )
        .scopes(["read:user", "user:email"])
        .store_tokens();
        if let Some(secret) = config
            .github_client_secret
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            provider = provider.client_secret(secret);
        }
        builder = builder.provider(provider);
        true
    } else {
        false
    };

    let auth = builder.build()?;
    let runtime = AuthRuntime {
        http,
        github_api_base,
        admin_github_logins: admin_logins,
        github_enabled,
        tokens: SqlStore::new(pool),
    };
    Ok((auth, runtime))
}

/// Guard proof of a signed-in user session.
#[derive(Clone)]
pub struct SignedIn(pub Session<ShelterUsers>);

impl Guard for SignedIn {}

treat_auth::guard!(SignedIn, Session<ShelterUsers>, AppState);

/// Optional signed-in user; never rejects.
#[derive(Clone)]
pub struct Visitor(pub MaybeSignedIn<ShelterUsers>);

treat_auth::guard!(Visitor, MaybeSignedIn<ShelterUsers>, AppState);

/// Guard proof of a native-route caller (either cookie session or bearer API token).
#[derive(Clone)]
pub struct ApiCaller(pub Caller<ShelterUsers>);

impl Guard for ApiCaller {}

treat_auth::guard!(ApiCaller, Caller<ShelterUsers>, AppState);

/// The authenticated caller of a Shelter protocol request (decision 1 of the CLI auth work; D1
/// of `agent-docs/proposals.md`): every route under `/api/shelter/v1` takes it, and the Git
/// Smart HTTP middleware checks the same credentials with [`header_user`]. It accepts
///
/// - `Authorization: Bearer <token>`, authenticated by `treat-auth` as [`ApiCaller`]'s bearer
///   path does (API tokens, with its sign-in throttle);
/// - `Authorization: Basic …` whose password is an API token, as `git` sends it; the user name
///   is ignored ([`token_user`]).
///
/// A request without credentials, with another scheme, or with a wrong, ended, or revoked token
/// fails with status 401 (protocol code `unauthorized`); `treat-auth`'s refusals keep their
/// status (403 `forbidden`, 429 `rate_limited`). Session cookies are not read: the protocol has
/// no browser callers, so it needs no cross-site check.
#[derive(Clone)]
pub struct ProtocolCaller(pub user::Model);

impl Guard for ProtocolCaller {}

impl FromTreatRequest<AppState> for ProtocolCaller {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        match protocol_credential(context.headers()) {
            Some(ProtocolCredential::Bearer(_)) => {
                Bearer::<ShelterUsers>::from_request_context(context)
                    .await
                    .map(|bearer| Self(bearer.into_user()))
            }
            Some(ProtocolCredential::Basic(token)) => token_user(state, &token)
                .await?
                .map(Self)
                .ok_or_else(unauthorized),
            None => Err(unauthorized()),
        }
    }
}

/// The caller of a REST read (`GET /api/v1/...`): an [`ApiCaller`] (a browser session or a bearer
/// token), or an API token as the HTTP Basic password, which `curl --netrc` and Nix's
/// `netrc-file` send, so tools without bearer tokens can download release archives. A wrong,
/// ended, or revoked Basic token fails with status 401, as for [`ProtocolCaller`].
#[derive(Clone)]
pub struct ReadCaller(pub user::Model);

impl Guard for ReadCaller {}

impl FromTreatRequest<AppState> for ReadCaller {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        if let Some(ProtocolCredential::Basic(token)) = protocol_credential(context.headers()) {
            return token_user(state, &token)
                .await?
                .map(Self)
                .ok_or_else(unauthorized);
        }
        ApiCaller::from_treat_request(context, state)
            .await
            .map(|caller| Self(caller.0.into_user()))
    }
}

/// The failure of a protocol or Git Smart HTTP request without valid credentials.
pub fn unauthorized() -> treat::Error {
    treat::Error::public(
        "authentication required: send an API token as `Authorization: Bearer <token>` or as \
         the HTTP Basic password",
    )
    .with_code(codes::SIGNED_OUT)
    .with_status(FailureStatus::UNAUTHORIZED)
}

/// The credentials of the `Authorization` header of a protocol or Git Smart HTTP request.
#[derive(Debug, PartialEq, Eq)]
pub enum ProtocolCredential<'a> {
    /// `Bearer <token>`.
    Bearer(&'a str),
    /// The password of `Basic base64(user:password)`: an API token.
    Basic(String),
}

/// The credentials of `headers`, or `None` without an `Authorization` header, with one that
/// isn't visible ASCII, with another scheme, or with an empty token or malformed `Basic` value.
pub fn protocol_credential(headers: &HeaderMap) -> Option<ProtocolCredential<'_>> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = value.split_once(' ')?;
    let rest = rest.trim();
    if scheme.eq_ignore_ascii_case("bearer") {
        return (!rest.is_empty()).then_some(ProtocolCredential::Bearer(rest));
    }
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(decode_base64(rest)?).ok()?;
    let (_user, password) = decoded.split_once(':')?;
    (!password.is_empty()).then(|| ProtocolCredential::Basic(password.to_owned()))
}

/// The user of the credentials of `headers` (Bearer or Basic, both read as API tokens), or
/// `None` without valid ones. For callers outside a Treat request context, such as the Git
/// Smart HTTP middleware; Treat routes take [`ProtocolCaller`].
pub async fn header_user(
    state: &AppState,
    headers: &HeaderMap,
) -> treat::Result<Option<user::Model>> {
    match protocol_credential(headers) {
        Some(ProtocolCredential::Bearer(token)) => token_user(state, token).await,
        Some(ProtocolCredential::Basic(token)) => token_user(state, &token).await,
        None => Ok(None),
    }
}

/// The user of the API token `token`, or `None` when the auth store has no live token with its
/// SHA-256 hash: `treat-auth`'s lookup ([`AuthStore::api_token`](treat_auth::AuthStore)), which
/// also ends the tokens of banned users and of old token versions.
pub async fn token_user(state: &AppState, token: &str) -> treat::Result<Option<user::Model>> {
    if token.is_empty() {
        return Ok(None);
    }
    let key = ApiTokenKey(sha2::Sha256::digest(token.as_bytes()).into());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let Some(found) = state.auth_runtime.tokens.api_token(&key, now).await? else {
        return Ok(None);
    };
    let Ok(id) = found.user.parse::<UserId>() else {
        return Ok(None);
    };
    user::Entity::find_by_id(id)
        .one(&state.db)
        .await
        .map_err(|err| treat::Error::internal(format!("failed to load user: {err}")))
}

/// Decodes standard base64 (RFC 4648 §4), with or without padding.
fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut bits = 0_u32;
    let mut count = 0_u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
            bits &= (1 << count) - 1;
        }
    }
    // A single leftover character carries fewer than 8 bits: not base64.
    (count < 6).then_some(out)
}

/// Guard proof of a signed-in server administrator (`user.is_admin == true`).
#[derive(Clone, Debug)]
pub struct Admin(pub Session<ShelterUsers>);

impl Guard for Admin {}

impl FromTreatRequest<AppState> for Admin {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(
        context: &RequestContext,
        _state: &AppState,
    ) -> treat::Result<Self> {
        let session = Session::<ShelterUsers>::from_request_context(context).await?;
        if !session.user().is_admin {
            return Err(treat::Error::public("admin access required")
                .with_code(codes::REFUSED)
                .with_status(FailureStatus::FORBIDDEN));
        }
        Ok(Self(session))
    }
}

#[derive(Deserialize)]
struct GitHubUserLogin {
    login: String,
}

#[derive(Deserialize)]
struct GitHubUserProfile {
    id: u64,
    login: String,
    name: Option<String>,
    avatar_url: Option<String>,
    bio: Option<String>,
    email: Option<String>,
}

#[derive(Deserialize)]
struct GitHubUserEmail {
    email: String,
    primary: bool,
    verified: bool,
}

/// Syncs GitHub identity fields and, until customized in Shelter, the display name and bio.
/// Also grants bootstrap admins their role and marks any matching invite as accepted.
pub async fn sync_github_profile(
    state: &AppState,
    existing: &user::Model,
) -> treat::Result<user::Model> {
    let token = state.auth.provider_token(existing, GITHUB_PROVIDER).await?;
    let api_base = &state.auth_runtime.github_api_base;

    let profile: GitHubUserProfile = state
        .auth_runtime
        .http
        .get(format!("{api_base}/user"))
        .bearer_auth(token.access_token())
        .header(
            treat_auth::reqwest::header::ACCEPT,
            "application/vnd.github+json",
        )
        .send()
        .await
        .and_then(treat_auth::reqwest::Response::error_for_status)
        .map_err(|err| {
            treat::Error::internal(format!(
                "failed to fetch GitHub profile: {}",
                err.without_url()
            ))
        })?
        .json()
        .await
        .map_err(|err| treat::Error::internal(format!("invalid GitHub profile JSON: {err}")))?;

    let login_lower = normalize_github_login(&profile.login);
    let email = resolve_github_email(state, token.access_token(), &profile, &login_lower).await;
    let is_admin = existing.is_admin
        || state
            .auth_runtime
            .admin_github_logins
            .contains(&login_lower);

    // Take the write lock before checking the customization flag so sign-in cannot undo an edit.
    let txn = state.db.begin().await?;
    let mut active = existing.clone().into_active_model();
    active.username = Set(profile.login.clone());
    active.email = Set(email);
    active.avatar_url = Set(profile.avatar_url.filter(|url| !url.trim().is_empty()));
    active.is_admin = Set(is_admin);
    let mut updated = active.update(&txn).await?;
    if !updated.profile_customized {
        let mut active = updated.into_active_model();
        active.display_name = Set(profile
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(&profile.login)
            .to_owned());
        active.bio = Set(profile.bio.unwrap_or_default());
        updated = active.update(&txn).await?;
    }
    txn.commit().await?;

    if let Some(invite) = server_invite::Entity::find()
        .filter(server_invite::Column::GithubLogin.eq(&login_lower))
        .filter(server_invite::Column::AcceptedAt.is_null())
        .one(&state.db)
        .await
        .map_err(|err| treat::Error::internal(format!("failed to query server invite: {err}")))?
    {
        let mut invite = invite.into_active_model();
        invite.accepted_user_id = Set(Some(updated.id.clone()));
        invite.accepted_at = Set(Some(Utc::now()));
        invite.update(&state.db).await.map_err(|err| {
            treat::Error::internal(format!("failed to mark invite accepted: {err}"))
        })?;
    }

    Ok(updated)
}

async fn resolve_github_email(
    state: &AppState,
    access_token: &str,
    profile: &GitHubUserProfile,
    login_lower: &str,
) -> String {
    if let Some(email) = profile
        .email
        .as_deref()
        .map(str::trim)
        .filter(|email| !email.is_empty())
    {
        return email.to_ascii_lowercase();
    }

    let emails_url = format!("{}/user/emails", state.auth_runtime.github_api_base);
    if let Ok(resp) = state
        .auth_runtime
        .http
        .get(&emails_url)
        .bearer_auth(access_token)
        .header(
            treat_auth::reqwest::header::ACCEPT,
            "application/vnd.github+json",
        )
        .send()
        .await
        && let Ok(resp) = resp.error_for_status()
        && let Ok(emails) = resp.json::<Vec<GitHubUserEmail>>().await
    {
        let picked = emails
            .iter()
            .find(|e| e.primary && e.verified)
            .or_else(|| emails.iter().find(|e| e.verified))
            .or_else(|| emails.iter().find(|e| e.primary))
            .or_else(|| emails.first());
        if let Some(entry) = picked {
            let trimmed = entry.email.trim();
            if !trimmed.is_empty() {
                return trimmed.to_ascii_lowercase();
            }
        }
    }

    format!("{}+{login_lower}@users.noreply.github.com", profile.id)
}

/// Handles `GET /sign-in/github/callback`.
pub async fn github_callback(
    state: &AppState,
    context: &RequestContext,
    query: &Callback,
) -> Response {
    let response = NativeResponse::new();
    let result = match state.auth.provider(GITHUB_PROVIDER) {
        Ok(provider) => provider.callback(context, &response, query).await,
        Err(error) => Err(error),
    };
    let answer = match result {
        Ok(signed_in) => match sync_github_profile(state, &signed_in.user).await {
            Ok(_) => treat::redirect_local(signed_in.next),
            Err(error) => error,
        },
        Err(error) => error,
    };
    response.into_response(answer)
}

/// Private account summary for the current viewer.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct CurrentUser {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub bio: String,
    pub email: String,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
}

impl From<&user::Model> for CurrentUser {
    fn from(model: &user::Model) -> Self {
        Self {
            id: model.id.as_str().to_owned(),
            username: model.username.clone(),
            display_name: model.display_name.clone(),
            bio: model.bio.clone(),
            email: model.email.clone(),
            avatar_url: model.avatar_url.clone(),
            is_admin: model.is_admin,
        }
    }
}

/// Form payload for starting GitHub OAuth sign-in.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct GitHubSignInStart {
    pub next: String,
}

/// Starts a GitHub OAuth2 sign-in flow and redirects the browser to GitHub.
#[treat::rpc(browser)]
pub async fn start_github_sign_in(
    state: &AppState,
    request: &RequestContext,
    response: &ResponseHeaders,
    form: ValidatedForm<GitHubSignInStart>,
) -> ActionResult<()> {
    let form = form.into_inner();
    let next = if form.next.is_empty() {
        "/".to_owned()
    } else {
        form.next
    };
    let location = state
        .auth
        .provider(GITHUB_PROVIDER)?
        .start(request, response, &next, None, &[])
        .await?;
    Err(treat::redirect(location).into())
}

/// Empty form payload for no-field form actions such as [`sign_out`].
#[treat::schema]
#[derive(Clone, Debug)]
pub struct EmptyForm {}

/// Signs out the current browser session and redirects to `/sign-in`.
#[treat::rpc(browser)]
pub async fn sign_out(
    state: &AppState,
    request: &RequestContext,
    response: &ResponseHeaders,
    _signed_in: Extract<SignedIn>,
    _form: ValidatedForm<EmptyForm>,
) -> ActionResult<()> {
    state.auth.sign_out(request, response).await?;
    Err(treat::redirect_local("/sign-in").into())
}

/// Returns the currently signed-in user (protected by [`SignedIn`]).
#[treat::rpc]
pub async fn current_user(signed_in: Extract<SignedIn>) -> CurrentUser {
    CurrentUser::from(signed_in.0.0.user())
}

/// Returns the current visitor's user if signed in, or `None` (used on `/sign-in`).
#[treat::rpc]
pub async fn visitor_user(visitor: Extract<Visitor>) -> Option<CurrentUser> {
    visitor
        .0
        .0
        .0
        .as_ref()
        .map(|session| CurrentUser::from(session.user()))
}

/// Returns whether GitHub OAuth is configured on this server.
#[treat::rpc]
pub fn github_auth_enabled(state: &AppState) -> bool {
    state.auth_runtime.github_enabled
}

/// A pending GitHub-username invitation.
#[treat::schema]
#[derive(FromQueryResult)]
pub struct ServerInviteSummary {
    pub id: String,
    pub github_login: String,
    pub created_at: DateTime<Utc>,
    pub invited_by: Option<String>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct ContributorSummary {
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
    pub created_at: DateTime<Utc>,
}

#[treat::schema]
pub struct ContributorAdmin {
    pub pending_invites: Vec<ServerInviteSummary>,
    pub people: Vec<ContributorSummary>,
}

/// Form payload for inviting a contributor by GitHub username.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct CreateInviteForm {
    #[check(min_length(1))]
    pub github_login: String,
}

/// Form payload for revoking a pending server invite.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RevokeInviteForm {
    #[check(min_length(1))]
    pub invite_id: String,
}

/// Pending invitations and current members of this server (admin only).
#[treat::rpc]
pub async fn contributor_admin(
    state: &AppState,
    _admin: Extract<Admin>,
) -> treat::Result<ContributorAdmin> {
    let invites = server_invite::Entity::find()
        .filter(server_invite::Column::AcceptedAt.is_null())
        .join(JoinType::LeftJoin, server_invite::Relation::InvitedBy.def())
        .select_only()
        .columns([
            server_invite::Column::Id,
            server_invite::Column::GithubLogin,
            server_invite::Column::CreatedAt,
        ])
        .column_as(user::Column::Username, "invited_by")
        .order_by_desc(server_invite::Column::CreatedAt)
        .order_by_asc(server_invite::Column::GithubLogin)
        .into_model::<ServerInviteSummary>()
        .all(&state.db);
    let people = user::Entity::find()
        .select_only()
        .columns([
            user::Column::Username,
            user::Column::DisplayName,
            user::Column::AvatarUrl,
            user::Column::IsAdmin,
            user::Column::CreatedAt,
        ])
        .order_by_desc(user::Column::IsAdmin)
        .order_by_asc(user::Column::CreatedAt)
        .order_by_asc(user::Column::Username)
        .into_model::<ContributorSummary>()
        .all(&state.db);
    let (pending_invites, people) = tokio::try_join!(invites, people)?;
    Ok(ContributorAdmin {
        pending_invites,
        people,
    })
}

/// Creates a new server invite for a GitHub username (admin only) and redirects back to `/admin/invites`.
#[treat::rpc(browser)]
pub async fn create_invite(
    state: &AppState,
    admin: Extract<Admin>,
    form: ValidatedForm<CreateInviteForm>,
) -> ActionResult<()> {
    let login = normalize_github_login(&form.into_inner().github_login);
    if login.is_empty() {
        return Err(treat::Error::public("GitHub username cannot be empty")
            .with_status(FailureStatus::BAD_REQUEST)
            .into());
    }
    if server_invite::Entity::find()
        .filter(server_invite::Column::GithubLogin.eq(&login))
        .one(&state.db)
        .await
        .map_err(|err| treat::Error::internal(format!("failed to check invite: {err}")))?
        .is_none()
    {
        server_invite::ActiveModel {
            id: Set(ServerInviteId::new()),
            github_login: Set(login),
            invited_by_user_id: Set(Some(admin.0.0.user().id.clone())),
            accepted_user_id: Set(None),
            created_at: Set(Utc::now()),
            accepted_at: Set(None),
        }
        .insert(&state.db)
        .await
        .map_err(|err| treat::Error::internal(format!("failed to create invite: {err}")))?;
    }
    Err(treat::redirect_local("/admin/invites").into())
}

/// Revokes a server invite by ID (admin only) and redirects back to `/admin/invites`.
#[treat::rpc(browser)]
pub async fn revoke_invite(
    state: &AppState,
    _admin: Extract<Admin>,
    form: ValidatedForm<RevokeInviteForm>,
) -> ActionResult<()> {
    let id = ServerInviteId::parse(form.into_inner().invite_id.trim()).map_err(|_| {
        treat::Error::public("invalid invite id").with_status(FailureStatus::BAD_REQUEST)
    })?;
    server_invite::Entity::delete_by_id(id)
        .exec(&state.db)
        .await
        .map_err(|err| treat::Error::internal(format!("failed to revoke invite: {err}")))?;
    Err(treat::redirect_local("/admin/invites").into())
}
