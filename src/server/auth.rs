//! Invite-only GitHub sign-in on `treat-auth`, Shelter's guards, and API token callers. Bans and
//! server admins are in [`accounts`](crate::server::accounts).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use chrono::{DateTime, Utc};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use sea_orm::sea_query::{Expr, ExprTrait as _, OnConflict, SimpleExpr};
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, DatabaseTransaction,
    DbErr, EntityTrait, FromQueryResult, IntoActiveModel, JoinType, QueryFilter, QueryOrder,
    QuerySelect, RelationTrait,
};
use serde::Deserialize;
use sha2::Digest as _;
use treat::IntoError as _;
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::response::Response;
use treat::extract::{Extract, FromRequestContext, FromTreatRequest, Guard, Run};
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;
use treat::{FailureStatus, RequestContext, ResponseHeaders};
use treat_auth::reqwest;
use treat_auth::{
    Action, ApiTokenKey, Auth, AuthStore as _, Bearer, BuildError, Callback, Caller, ClientAddress,
    Decision, Event, Identity, Mail, Mailer, MaybeSignedIn, NativeResponse, NewUser, Provider,
    SESSION_COOKIE, ServerSessions, Session, SessionKey, SignedOut, SqlStore, Throttle, Users,
    codes,
};

use crate::AppState;
use crate::server::accounts::Streams;
use crate::server::db::write_txn;
use crate::server::entities::{listed_admin, server_invite, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::page_cache::Fill;
use crate::server::site_access::SiteAccess;
use crate::server::tokens;
use crate::server::typeid::{ServerInviteId, UserId};

/// Name of the GitHub OAuth2 provider registered with `treat-auth`.
pub const GITHUB_PROVIDER: &str = "github";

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

/// Configuration for building Shelter's [`Auth`] service. No `Debug`: it holds the master key
/// and the OAuth client secret.
#[derive(Clone)]
pub struct AuthConfig {
    pub origin: String,
    pub auth_key: Vec<u8>,
    pub github_client_id: Option<String>,
    pub github_client_secret: Option<String>,
    pub admin_github_logins: BTreeSet<String>,
    pub github_endpoints: GitHubEndpoints,
    /// Addresses and networks of reverse proxies, whose `X-Forwarded-For` names the client.
    pub trusted_proxies: Vec<String>,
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

/// `value` trimmed, or `None` when it is missing or blank.
pub(crate) fn non_blank(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

/// GitHub's REST API, for sign-up checks and profile sync.
struct GitHub {
    http: reqwest::Client,
    api_base: String,
    /// The OAuth app's client ID and secret, which raise GitHub's limit from 60 requests an hour
    /// for each address to 5,000 for the app.
    app: Option<(String, String)>,
    admin_logins: BTreeSet<String>,
}

impl GitHub {
    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.http
            .get(format!("{}{path}", self.api_base))
            .header(reqwest::header::ACCEPT, "application/vnd.github+json")
    }

    async fn login_by_id(&self, subject: &str) -> treat::Result<Option<String>> {
        let mut request = self.get(&format!("/user/{subject}"));
        if let Some((id, secret)) = &self.app {
            request = request.basic_auth(id, Some(secret));
        }
        let response = request.send().await.map_err(|err| {
            treat::Error::internal(format!(
                "failed to query GitHub user by id: {}",
                err.without_url()
            ))
        })?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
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

/// Shelter's [`Users`] implementation backed by SeaORM `users` and `server_invites`.
#[derive(Clone)]
pub struct ShelterUsers {
    db: DatabaseConnection,
    github: Arc<GitHub>,
}

impl Users for ShelterUsers {
    type User = user::Model;
    type Id = UserId;

    fn id(user: &user::Model) -> UserId {
        user.id.clone()
    }

    async fn load(&self, id: &UserId) -> treat::Result<Option<user::Model>> {
        Ok(user::Entity::find_by_id(id.clone()).one(&self.db).await?)
    }

    async fn create(&self, new: NewUser<'_>) -> treat::Result<user::Model> {
        let id = UserId::new();
        let email = new.email.map(str::to_owned);
        let model = user::ActiveModel {
            username: Set(placeholder_username(&id)),
            email: Set(email.unwrap_or_else(|| placeholder_email(&id))),
            id: Set(id),
            display_name: Set("GitHub User".to_owned()),
            bio: Set(String::new()),
            avatar_url: Set(None),
            is_admin: Set(false),
            created_at: Set(Utc::now()),
            ..Default::default()
        };
        Ok(model.insert(&self.db).await?)
    }

    async fn delete(&self, id: &UserId) -> treat::Result<()> {
        user::Entity::delete_by_id(id.clone())
            .exec(&self.db)
            .await?;
        Ok(())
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
                let Some(login) = self.github.login_by_id(subject).await? else {
                    return Ok(Decision::Refuse);
                };
                if self.github.admin_logins.contains(&login) {
                    let holder = listed_admin::Entity::find_by_id(&login)
                        .one(&self.db)
                        .await?;
                    if holder.is_none_or(|holder| holder.github_id == subject) {
                        return Ok(Decision::Allow);
                    }
                    tracing::warn!(
                        github_login = %login,
                        github_id = %subject,
                        "a login of the admin list belongs to another GitHub account now"
                    );
                }
                let invited = server_invite::Entity::find()
                    .filter(server_invite::Column::GithubLogin.eq(&login))
                    .filter(server_invite::Column::AcceptedAt.is_null())
                    .one(&self.db)
                    .await?;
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

/// The username of an account until its sign-in reads that of GitHub, and of one whose login
/// another account took over.
fn placeholder_username(id: &UserId) -> String {
    format!("gh_{id}")
}

/// Like [`placeholder_username`].
fn placeholder_email(id: &UserId) -> String {
    format!("{id}@users.noreply.github.com")
}

/// Logs `treat-auth` security notices instead of sending them.
#[derive(Clone, Copy, Debug, Default)]
struct LoggingMailer;

impl Mailer for LoggingMailer {
    async fn send(&self, mail: Mail) -> treat::Result<()> {
        tracing::info!(?mail, "treat-auth mailer notice");
        Ok(())
    }
}

/// Runtime metadata shared with the GitHub OAuth callback and profile sync.
#[derive(Clone)]
pub struct AuthRuntime {
    github: Arc<GitHub>,
    pub github_enabled: bool,
    /// Public origin of this Shelter server (scheme + host + optional port, no trailing slash).
    pub origin: String,
    /// The auth store of `treat-auth`, read by [`token_user`] for the API tokens that reach the
    /// server outside a Treat request context (HTTP Basic passwords, Git Smart HTTP).
    pub tokens: SqlStore,
    /// The open live streams, which a ban closes.
    pub streams: Streams,
    /// Signs the challenges of [`signing_keys`](crate::server::signing_keys).
    pub(crate) challenge_key: [u8; 32],
    /// The sign-ins to hosted sites.
    pub(crate) site_access: Arc<SiteAccess>,
}

/// How long GitHub may take for one answer.
const GITHUB_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a browser session lives from its sign-in.
pub(crate) const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// How often one client address may fail each step of signing in (a callback from GitHub, a bearer
/// token, the user code of a device) in a minute.
pub(crate) const SIGN_IN_ATTEMPTS: u64 = 30;

pub fn build_auth(
    db: DatabaseConnection,
    pool: treat::assets::sqlx::SqlitePool,
    config: AuthConfig,
) -> Result<(Auth<ShelterUsers>, AuthRuntime), BuildError> {
    let http = reqwest::Client::builder()
        .user_agent(concat!("shelter-server/", env!("CARGO_PKG_VERSION")))
        .timeout(GITHUB_TIMEOUT)
        .build()
        .expect("a client with only a user agent and a timeout builds");
    let api_base = config
        .github_endpoints
        .api_base
        .trim_end_matches('/')
        .to_owned();
    let provider = github_provider(&config, &api_base);
    let github_enabled = provider.is_some();
    let app = non_blank(config.github_client_id.as_deref())
        .zip(non_blank(config.github_client_secret.as_deref()))
        .map(|(id, secret)| (id.to_owned(), secret.to_owned()));
    let github = Arc::new(GitHub {
        http: http.clone(),
        api_base,
        app,
        admin_logins: config.admin_github_logins,
    });
    let users = ShelterUsers {
        db,
        github: github.clone(),
    };
    let mut builder = Auth::builder(users, SqlStore::new(pool.clone()))
        .origin(&config.origin)
        .key(&config.auth_key)
        .mailer(LoggingMailer)
        .sessions(ServerSessions::new().lifetime(SESSION_LIFETIME))
        .on_signed_out(SignedOut::Redirect(treat::href!("/sign-in").into()))
        .client_address(ClientAddress::forwarded(config.trusted_proxies))
        .throttle(Throttle::recommended().attempts(SIGN_IN_ATTEMPTS, Duration::from_secs(60)))
        .http_client(http)
        .device_client(crate::server::device::client())
        .device_verification(crate::server::device::verification_path());
    if let Some(provider) = provider {
        builder = builder.provider(provider);
    }
    let auth = builder.build()?;
    let origin = config.origin.trim_end_matches('/').to_owned();
    let runtime = AuthRuntime {
        github,
        github_enabled,
        origin,
        tokens: SqlStore::new(pool),
        streams: Streams::default(),
        challenge_key: blake3::derive_key(
            "shelter 2026-12-27 signing key challenge",
            &config.auth_key,
        ),
        site_access: Arc::new(SiteAccess::new(&config.auth_key)),
    };
    Ok((auth, runtime))
}

/// The GitHub OAuth2 provider, or `None` without a client ID.
fn github_provider(config: &AuthConfig, api_base: &str) -> Option<Provider> {
    let client_id = non_blank(config.github_client_id.as_deref())?;
    let provider = Provider::oauth2(
        GITHUB_PROVIDER,
        client_id,
        &config.github_endpoints.authorization_url,
        &config.github_endpoints.token_url,
        &format!("{api_base}/user"),
        "id",
        treat::href!("/sign-in/github/callback"),
    )
    .scopes(["read:user", "user:email"])
    .store_tokens();
    Some(match non_blank(config.github_client_secret.as_deref()) {
        Some(secret) => provider.client_secret(secret),
        None => provider,
    })
}

#[derive(Clone)]
pub struct SignedIn(pub Session<ShelterUsers>);

impl SignedIn {
    pub fn user(&self) -> &user::Model {
        self.0.user()
    }
}

impl Guard for SignedIn {}

treat_auth::guard!(SignedIn, Session<ShelterUsers>, AppState);

/// Optional signed-in user; never rejects.
#[derive(Clone)]
pub struct Visitor {
    session: MaybeSignedIn<ShelterUsers>,
    /// The page that the request renders for the cache.
    fill: Option<Fill>,
}

impl FromTreatRequest<AppState> for Visitor {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, _: &AppState) -> treat::Result<Self> {
        Ok(Self {
            session: MaybeSignedIn::from_request_context(context).await?,
            fill: context.extensions().get::<Fill>().cloned(),
        })
    }
}

impl Visitor {
    pub fn session(&self) -> Option<&Session<ShelterUsers>> {
        self.session.0.as_ref()
    }

    /// Whether the reads of the request are within the limits of visitors
    /// ([`visitors`](crate::server::visitors)). Those of a shared page that renders for a user are
    /// not.
    pub fn is_limited(&self) -> bool {
        self.user().is_none() && !self.fill.as_ref().is_some_and(Fill::is_of_user)
    }

    /// Keeps the page that the request renders out of the cache.
    pub fn fail_page(&self) {
        if let Some(fill) = &self.fill {
            fill.fail();
        }
    }

    /// The user, or `None` without an account.
    pub fn user(&self) -> Option<&user::Model> {
        self.session().map(|session| session.user())
    }

    pub fn id(&self) -> Option<&UserId> {
        self.user().map(|user| &user.id)
    }
}

/// Whether a request with `headers` is of a user: its cookie is that of a live session of an
/// account without a ban. For application layers, which have no request context; everything else
/// takes [`Visitor`].
///
/// It keeps nothing, and a cookie that names no session costs one lookup by key, or none without
/// the form of an ID. If the lookup fails, the request counts as a visitor's.
pub async fn has_user(state: &AppState, headers: &HeaderMap) -> bool {
    for key in session_keys(headers) {
        match is_live(&state.auth_runtime.tokens, &key).await {
            Ok(true) => return true,
            Ok(false) => {}
            Err(err) => tracing::warn!("a session could not be read: {err}"),
        }
    }
    false
}

/// Whether the session with `key` has not ended, and its user has no ban.
async fn is_live(store: &SqlStore, key: &SessionKey) -> treat::Result<bool> {
    Ok(live_user(store, key).await?.is_some())
}

/// The user of the session with `key`, unless it has ended or its user has a ban.
async fn live_user(store: &SqlStore, key: &SessionKey) -> treat::Result<Option<String>> {
    let Some(session) = store.session(key).await? else {
        return Ok(None);
    };
    let now = Utc::now().timestamp();
    if i64::try_from(session.expires).is_ok_and(|end| end <= now) {
        return Ok(None);
    }
    // `None` for a user with a ban.
    let version = store.session_version(&session.user).await?;
    Ok((version == Some(session.session_version)).then_some(session.user))
}

/// The user of the session with `key` now, as long as it is live. For the hosted sites, which get no
/// session cookie ([`site_access`](crate::server::site_access)).
pub(crate) async fn session_user(state: &AppState, key: &SessionKey) -> ApiResult<Option<UserId>> {
    let user = live_user(&state.auth_runtime.tokens, key).await;
    let user = user.map_err(ApiError::internal)?;
    user.map(|user| user.parse().map_err(ApiError::internal))
        .transpose()
}

/// The key of the live session of `user` that a cookie of `headers` names.
pub(crate) async fn session_of(
    state: &AppState,
    headers: &HeaderMap,
    user: &UserId,
) -> ApiResult<Option<SessionKey>> {
    for key in session_keys(headers) {
        if session_user(state, &key).await?.as_ref() == Some(user) {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// The keys of the sessions that the cookies of `headers` name.
///
/// Treat reads the cookie without the prefix in a development build, and the other in all others. A
/// browser can have both, as cookies don't differ by port.
fn session_keys(headers: &HeaderMap) -> impl Iterator<Item = SessionKey> {
    session_cookies()
        .into_iter()
        .filter_map(|name| session_key(headers, name))
}

fn session_cookies() -> [&'static str; 2] {
    [SESSION_COOKIE, SESSION_COOKIE.trim_start_matches("__Host-")]
}

/// The key of the session that the first cookie `name` of `headers` names, as Treat reads it.
fn session_key(headers: &HeaderMap, name: &str) -> Option<SessionKey> {
    let id = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|cookies| cookies.to_str().ok())
        .flat_map(|cookies| cookies.split(';'))
        .filter_map(|cookie| cookie.split_once('='))
        .find_map(|(key, id)| (key.trim() == name).then(|| id.trim()))?;
    session_key_of(id)
}

/// The key of the session with the ID `id`, if that has the form of one.
fn session_key_of(id: &str) -> Option<SessionKey> {
    let form = id.len() == 64 && shelter_proto::ids::is_lower_hex(id);
    form.then(|| SessionKey::from_bytes(sha2::Sha256::digest(id).into()))
}

/// What a request signed in with, for work that goes on after it: signing out or revoking the
/// token ends that too.
#[derive(Clone, Debug)]
pub enum Credential {
    /// The sessions that the cookies name, of which one was read.
    Sessions(Vec<SessionKey>),
    Token(ApiTokenKey),
}

impl Credential {
    pub(crate) fn of(headers: &HeaderMap) -> Self {
        match protocol_credential(headers) {
            Some(ProtocolCredential::Bearer(token)) => Self::Token(tokens::token_key(token)),
            Some(ProtocolCredential::Basic(token)) => Self::Token(tokens::token_key(&token)),
            None => Self::Sessions(session_keys(headers).collect()),
        }
    }

    /// Fails with `401 unauthorized` once the session or the token has ended.
    pub(crate) async fn check(&self, state: &AppState) -> ApiResult<()> {
        let store = &state.auth_runtime.tokens;
        let live = match self {
            Self::Sessions(keys) => {
                let mut live = false;
                for key in keys {
                    live = live || is_live(store, key).await.map_err(ApiError::internal)?;
                }
                live
            }
            Self::Token(key) => {
                let found = store.api_token(key, tokens::now()).await;
                found.map_err(ApiError::internal)?.is_some()
            }
        };
        if live {
            return Ok(());
        }
        Err(ApiError::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "you signed out, or the API token was revoked",
        ))
    }
}

/// A native-route caller: a cookie session or a bearer API token.
#[derive(Clone)]
pub struct ApiCaller(pub Caller<ShelterUsers>);

impl ApiCaller {
    pub fn user(&self) -> &user::Model {
        self.0.user()
    }
}

impl Guard for ApiCaller {}

treat_auth::guard!(ApiCaller, Caller<ShelterUsers>, AppState);

/// The authenticated caller of a Shelter protocol request: every route under `/api/shelter/v1`
/// takes it, and so does the Git Smart HTTP adapter (`git_http::serve`). It accepts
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
            Some(ProtocolCredential::Basic(token)) => basic_user(state, &token).await.map(Self),
            None => Err(unauthorized()),
        }
    }
}

/// The reader of a public part of the protocol or of Git: the caller of a request with an
/// `Authorization` header, as [`ProtocolCaller`] takes it, or a visitor (`None`) without one. Wrong
/// credentials are refused, not read as a visitor's, so that a client learns of an ended token.
#[derive(Clone)]
pub struct ProtocolReader(pub Option<user::Model>);

impl Guard for ProtocolReader {}

impl FromTreatRequest<AppState> for ProtocolReader {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        if !context.headers().contains_key(header::AUTHORIZATION) {
            return Ok(Self(None));
        }
        let caller = ProtocolCaller::from_treat_request(context, state).await?;
        Ok(Self(Some(caller.0)))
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
            return basic_user(state, &token).await.map(Self);
        }
        ApiCaller::from_treat_request(context, state)
            .await
            .map(|caller| Self(caller.0.into_user()))
    }
}

/// The reader of the REST API: a [`ReadCaller`] for a request with an `Authorization` header, else
/// the user of the browser session, or a visitor (`None`) without one.
#[derive(Clone)]
struct RestReader(pub Option<user::Model>);

impl Guard for RestReader {}

impl FromTreatRequest<AppState> for RestReader {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        if context.headers().contains_key(header::AUTHORIZATION) {
            let caller = ReadCaller::from_treat_request(context, state).await?;
            return Ok(Self(Some(caller.0)));
        }
        let visitor = Visitor::from_treat_request(context, state).await?;
        Ok(Self(visitor.user().cloned()))
    }
}

/// Extracts a `shld_` job-scoped debug bearer token from `Authorization: Bearer shld_...`.
fn debug_bearer_token(headers: &HeaderMap) -> Option<&str> {
    match protocol_credential(headers) {
        Some(ProtocolCredential::Bearer(tok)) if tok.starts_with("shld_") => Some(tok),
        _ => None,
    }
}

/// REST write / MCP caller: accepts either a normal [`ApiCaller`] (browser session or API token)
/// or a job-scoped `shld_` debug token. Handlers MUST verify that a `DebugToken` is only used on
/// its authorized CI job's debug routes or scoped MCP tools.
#[derive(Clone)]
pub struct RestOrDebugCaller(pub crate::server::ci_debug::DebugCaller);

impl Guard for RestOrDebugCaller {}

impl FromTreatRequest<AppState> for RestOrDebugCaller {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        if let Some(raw) = debug_bearer_token(context.headers()) {
            let identity = crate::server::ci_debug::verify_debug_token(state, raw)
                .await
                .map_err(ApiError::into_error)?;
            return Ok(Self(crate::server::ci_debug::DebugCaller::DebugToken(
                identity,
            )));
        }
        let caller = ApiCaller::from_treat_request(context, state).await?;
        Ok(Self(crate::server::ci_debug::DebugCaller::User(
            caller.0.into_user(),
            Some(Credential::of(context.headers())),
        )))
    }
}

/// REST read caller: like [`RestReader`], also accepting a `shld_` debug token for CI debug
/// reads and TTY WebSocket upgrades.
#[derive(Clone)]
pub struct RestOrDebugReader {
    pub caller: Option<crate::server::ci_debug::DebugCaller>,
    /// Whether the request may become a WebSocket. A browser lets any site open one with the user's
    /// session cookie, so without credentials of its own it must come from a page of this server.
    pub may_upgrade: bool,
}

impl Guard for RestOrDebugReader {}

impl FromTreatRequest<AppState> for RestOrDebugReader {
    type Rejection = treat::Error;

    const RUN: Run<Self> = Run::per_request();

    async fn from_treat_request(context: &RequestContext, state: &AppState) -> treat::Result<Self> {
        if let Some(raw) = debug_bearer_token(context.headers()) {
            let identity = crate::server::ci_debug::verify_debug_token(state, raw)
                .await
                .map_err(ApiError::into_error)?;
            return Ok(Self {
                caller: Some(crate::server::ci_debug::DebugCaller::DebugToken(identity)),
                may_upgrade: true,
            });
        }
        let reader = RestReader::from_treat_request(context, state).await?;
        Ok(Self {
            may_upgrade: context.headers().contains_key(header::AUTHORIZATION)
                || reader.0.is_none()
                || context.same_origin(),
            caller: reader.0.map(|user| {
                let credential = Some(Credential::of(context.headers()));
                crate::server::ci_debug::DebugCaller::User(user, credential)
            }),
        })
    }
}

/// The user of the API token of a `Basic` password; a wrong one is [`unauthorized`].
async fn basic_user(state: &AppState, token: &str) -> treat::Result<user::Model> {
    token_user(state, token).await?.ok_or_else(unauthorized)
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
enum ProtocolCredential<'a> {
    /// `Bearer <token>`.
    Bearer(&'a str),
    /// The password of `Basic base64(user:password)`: an API token. Owned, as it is decoded.
    Basic(String),
}

/// Standard base64 (RFC 4648 §4), with or without padding, as HTTP clients send `Basic`
/// credentials.
const BASIC_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// The credentials of `headers`, or `None` without an `Authorization` header, with one that
/// isn't visible ASCII, with another scheme, or with an empty token or malformed `Basic` value.
fn protocol_credential(headers: &HeaderMap) -> Option<ProtocolCredential<'_>> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = value.split_once(' ')?;
    let rest = rest.trim();
    if scheme.eq_ignore_ascii_case("bearer") {
        return (!rest.is_empty()).then_some(ProtocolCredential::Bearer(rest));
    }
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = String::from_utf8(BASIC_BASE64.decode(rest).ok()?).ok()?;
    let (_user, password) = decoded.split_once(':')?;
    (!password.is_empty()).then(|| ProtocolCredential::Basic(password.to_owned()))
}

/// The user of the API token `token`, or `None` when the auth store has no live token with its
/// SHA-256 hash: `treat-auth`'s lookup ([`AuthStore::api_token`](treat_auth::AuthStore)), which
/// also ends the tokens of banned users and of old token versions.
async fn token_user(state: &AppState, token: &str) -> treat::Result<Option<user::Model>> {
    if token.is_empty() {
        return Ok(None);
    }
    let key = tokens::token_key(token);
    let Some(found) = state
        .auth_runtime
        .tokens
        .api_token(&key, tokens::now())
        .await?
    else {
        return Ok(None);
    };
    let Ok(id) = found.user.parse::<UserId>() else {
        return Ok(None);
    };
    Ok(user::Entity::find_by_id(id).one(&state.db).await?)
}

/// The user `id` as they are now, for work that goes on long after its request came in. One who is
/// banned or gone may do nothing more (`403 forbidden`).
pub(crate) async fn active_user(state: &AppState, id: &UserId) -> ApiResult<user::Model> {
    // The store gives no session version for a banned user.
    let version = state.auth_runtime.tokens.session_version(id.as_ref()).await;
    let active = version.map_err(ApiError::internal)?.is_some();
    let user = user::Entity::find_by_id(id.clone()).one(&state.db).await?;
    user.filter(|_| active)
        .ok_or_else(|| ApiError::forbidden("your account is banned or no longer exists"))
}

/// An SQL condition on the rows of `users`: accounts without a ban. For the users that something
/// stored names; those of a request signed in, which a banned one can't.
pub(crate) fn not_banned() -> SimpleExpr {
    Expr::cust(
        "NOT EXISTS (SELECT 1 FROM treat_auth_accounts ban WHERE ban.user_id = users.id AND ban.banned)",
    )
}

/// A signed-in server administrator (`user.is_admin`).
#[derive(Clone, Debug)]
pub struct Admin(pub Session<ShelterUsers>);

impl Admin {
    pub fn user(&self) -> &user::Model {
        self.0.user()
    }
}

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
/// Also makes the first account of a listed login an admin and marks any matching invite as accepted.
pub async fn sync_github_profile(
    state: &AppState,
    existing: &user::Model,
) -> treat::Result<user::Model> {
    let token = state.auth.provider_token(existing, GITHUB_PROVIDER).await?;
    let github = &state.auth_runtime.github;

    let profile: GitHubUserProfile = github
        .get("/user")
        .bearer_auth(token.access_token())
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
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
    let email = resolve_github_email(github, token.access_token(), &profile, &login_lower).await;

    // With the write lock from the start, so that a sign-in can't undo a profile edit.
    let txn = write_txn(&state.db).await?;
    let id = &existing.id;
    // GitHub gave the login or the address to this account, so another one that still has it here
    // hasn't signed in since it lost it.
    let same_login = Expr::cust_with_values("lower(username) = ?", [login_lower.clone()]);
    for (stale, column, placeholder) in [
        (
            same_login,
            user::Column::Username,
            placeholder_username as fn(&UserId) -> String,
        ),
        (
            user::Column::Email.eq(&email),
            user::Column::Email,
            placeholder_email,
        ),
    ] {
        let others = user::Entity::find()
            .filter(stale)
            .filter(user::Column::Id.ne(id.clone()))
            .all(&txn)
            .await?;
        for other in others {
            user::Entity::update_many()
                .col_expr(column, Expr::value(placeholder(&other.id)))
                .filter(user::Column::Id.eq(other.id))
                .exec(&txn)
                .await?;
        }
    }
    let listed = github.admin_logins.contains(&login_lower)
        && claim_listed_admin(&txn, &login_lower, &profile.id.to_string(), id).await?;
    let mut active = user::ActiveModel {
        id: Set(id.clone()),
        username: Set(profile.login.clone()),
        email: Set(email),
        avatar_url: Set(profile.avatar_url.filter(|url| !url.trim().is_empty())),
        ..Default::default()
    };
    if listed {
        active.is_admin = Set(true);
    }
    let mut updated = active.update(&txn).await?;
    if !updated.profile_customized {
        let mut active = updated.into_active_model();
        active.display_name = Set(non_blank(profile.name.as_deref())
            .unwrap_or(&profile.login)
            .to_owned());
        active.bio = Set(profile.bio.unwrap_or_default());
        updated = active.update(&txn).await?;
    }
    server_invite::Entity::update_many()
        .col_expr(
            server_invite::Column::AcceptedUserId,
            Expr::value(updated.id.clone()),
        )
        .col_expr(server_invite::Column::AcceptedAt, Expr::value(Utc::now()))
        .filter(server_invite::Column::GithubLogin.eq(&login_lower))
        .filter(server_invite::Column::AcceptedAt.is_null())
        .exec(&txn)
        .await?;
    txn.commit().await?;

    Ok(updated)
}

/// Binds `login` of the admin list to the GitHub account `github_id`, and tells whether that makes
/// its user `user` an admin: only once, so that the role can be taken away again.
async fn claim_listed_admin(
    txn: &DatabaseTransaction,
    login: &str,
    github_id: &str,
    user: &UserId,
) -> Result<bool, DbErr> {
    let claim = listed_admin::ActiveModel {
        github_login: Set(login.to_owned()),
        github_id: Set(github_id.to_owned()),
        user_id: Set(Some(user.clone())),
        created_at: Set(Utc::now()),
    };
    // A row without a user is of an account that was deleted.
    let again = OnConflict::column(listed_admin::Column::GithubLogin)
        .update_column(listed_admin::Column::UserId)
        .action_and_where(Expr::cust(
            "listed_admins.github_id = excluded.github_id AND listed_admins.user_id IS NULL",
        ))
        .to_owned();
    let claimed = listed_admin::Entity::insert(claim)
        .on_conflict(again)
        .exec_without_returning(txn)
        .await?;
    Ok(claimed > 0)
}

/// The email of `profile`: its public one, else the primary verified address, else another
/// verified one, else GitHub's noreply address. An unverified address is never taken: emails are
/// unique, so one could claim another account's address and break its sign-in.
async fn resolve_github_email(
    github: &GitHub,
    access_token: &str,
    profile: &GitHubUserProfile,
    login_lower: &str,
) -> String {
    if let Some(email) = non_blank(profile.email.as_deref()) {
        return email.to_ascii_lowercase();
    }

    let emails = async {
        github
            .get("/user/emails")
            .bearer_auth(access_token)
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<GitHubUserEmail>>()
            .await
    }
    .await;
    match emails {
        Ok(emails) => {
            let verified = || emails.iter().filter(|entry| entry.verified);
            if let Some(email) = verified()
                .find(|entry| entry.primary)
                .or_else(|| verified().next())
                .and_then(|entry| non_blank(Some(&entry.email)))
            {
                return email.to_ascii_lowercase();
            }
        }
        Err(err) => {
            tracing::warn!(
                github_login = %login_lower,
                "reading the GitHub emails failed, using the noreply address: {}",
                err.without_url()
            );
        }
    }

    format!("{}+{login_lower}@users.noreply.github.com", profile.id)
}

/// The route of [`github_callback`].
pub const GITHUB_CALLBACK: &str = "/sign-in/github/callback";

/// Ends a sign-in with GitHub. It renders nothing, and waits for GitHub. A sign-in that fails goes
/// back to `/sign-in`, which says why ([`SignInProblem`]).
pub async fn github_callback(
    state: &AppState,
    context: &RequestContext,
    query: &Callback,
) -> Response {
    let response = NativeResponse::new();
    let provider = match state.auth.provider(GITHUB_PROVIDER) {
        Ok(provider) => provider,
        Err(error) => return response.into_response(error),
    };
    let signed_in = match provider.callback(context, &response, query).await {
        Ok(signed_in) => signed_in,
        Err(error) => return response.into_response(sign_in_again(&error, None)),
    };
    let Err(error) = sync_github_profile(state, &signed_in.user).await else {
        return response.into_response(treat::redirect_local(signed_in.next));
    };
    // Without its profile the account may lack its name and its role. The next sign-in tries again.
    let mut answer = response.into_response(sign_in_again(&error, Some(&signed_in.next)));
    if let Err(error) = end_new_session(state, &signed_in.user, &mut answer).await {
        return NativeResponse::new().into_response(error);
    }
    answer
}

/// Ends the session of `user` whose cookie `answer` sets, and takes the cookie out.
async fn end_new_session(
    state: &AppState,
    user: &user::Model,
    answer: &mut Response,
) -> treat::Result<()> {
    let cookies: Vec<_> = answer
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .cloned()
        .collect();
    answer.headers_mut().remove(header::SET_COOKIE);
    for cookie in cookies {
        let session = cookie.to_str().ok().and_then(|cookie| {
            let (name, id) = cookie.split(';').next()?.split_once('=')?;
            let ours = session_cookies().contains(&name.trim());
            ours.then(|| session_key_of(id.trim()))?
        });
        match session {
            Some(key) => {
                state.auth.revoke(user, &key).await?;
            }
            None => {
                answer.headers_mut().append(header::SET_COOKIE, cookie);
            }
        }
    }
    Ok(())
}

/// Why a sign-in failed, as `/sign-in?problem=…` says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignInProblem {
    /// The account is not invited, or banned.
    Refused,
    TooManyAttempts,
    /// Cancelled at GitHub, too old, or GitHub did not answer.
    Failed,
}

impl SignInProblem {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::TooManyAttempts => "too_many_attempts",
            Self::Failed => "failed",
        }
    }
}

/// Goes back to `/sign-in`, which shows the problem that `error` is, and then to `next`.
fn sign_in_again(error: &treat::Error, next: Option<&str>) -> treat::Error {
    let problem = match error.code() {
        Some(codes::REFUSED) => SignInProblem::Refused,
        Some(codes::RATE_LIMITED) => SignInProblem::TooManyAttempts,
        _ => SignInProblem::Failed,
    };
    if problem == SignInProblem::Failed {
        tracing::warn!(%error, "a sign-in with GitHub failed");
    }
    let page = treat::href!("/sign-in");
    let mut location = format!("{}?problem={}", page.as_str(), problem.as_str());
    if let Some(next) = next {
        let next = utf8_percent_encode(next, NON_ALPHANUMERIC);
        location.push_str(&format!("&next={next}"));
    }
    treat::redirect_local(location)
}

/// Private account summary for the current viewer.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct CurrentUser {
    #[schema(as = String)]
    pub id: UserId,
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
            id: model.id.clone(),
            username: model.username.clone(),
            display_name: model.display_name.clone(),
            bio: model.bio.clone(),
            email: model.email.clone(),
            avatar_url: model.avatar_url.clone(),
            is_admin: model.is_admin,
        }
    }
}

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
    Err(treat::redirect_local(treat::href!("/sign-in")).into())
}

#[treat::rpc]
pub async fn current_user(signed_in: Extract<SignedIn>) -> CurrentUser {
    CurrentUser::from(signed_in.user())
}

/// The visitor's user, or `None` when signed out (used on `/sign-in`).
#[treat::rpc]
pub async fn visitor_user(visitor: Extract<Visitor>) -> Option<CurrentUser> {
    visitor.user().map(CurrentUser::from)
}

#[treat::rpc]
pub fn github_auth_enabled(state: &AppState) -> bool {
    state.auth_runtime.github_enabled
}

/// A pending GitHub-username invitation.
#[treat::schema]
#[derive(FromQueryResult)]
pub struct ServerInviteSummary {
    #[schema(as = String)]
    pub id: ServerInviteId,
    pub github_login: String,
    pub created_at: DateTime<Utc>,
    pub invited_by: Option<String>,
}

#[treat::schema]
#[derive(FromQueryResult)]
pub struct ContributorSummary {
    #[schema(as = String)]
    pub id: UserId,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub is_admin: bool,
    pub banned: bool,
    /// The viewer, who can't ban themselves.
    pub you: bool,
    pub created_at: DateTime<Utc>,
}

#[treat::schema]
pub struct ContributorAdmin {
    pub pending_invites: Vec<ServerInviteSummary>,
    pub people: Vec<ContributorSummary>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct CreateInviteForm {
    #[check(min_length(1))]
    pub github_login: String,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct RevokeInviteForm {
    #[schema(as = String)]
    pub invite_id: ServerInviteId,
}

/// Pending invitations and current members of this server (admin only).
#[treat::rpc]
pub async fn contributor_admin(
    state: &AppState,
    admin: Extract<Admin>,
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
            user::Column::Id,
            user::Column::Username,
            user::Column::DisplayName,
            user::Column::AvatarUrl,
            user::Column::IsAdmin,
            user::Column::CreatedAt,
        ])
        .expr_as(not_banned().not(), "banned")
        .expr_as(user::Column::Id.eq(admin.user().id.clone()), "you")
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

/// Invites a GitHub username (admin only), then shows `/admin/invites`. A pending invite of the
/// username stays as it is. One that was accepted is pending again, because the login may belong to
/// another GitHub account now.
#[treat::rpc(browser)]
pub async fn create_invite(
    state: &AppState,
    admin: Extract<Admin>,
    form: ValidatedForm<CreateInviteForm>,
) -> ActionResult<()> {
    let login = normalize_github_login(&form.into_inner().github_login);
    if login.is_empty() {
        return Err(field_issue("empty_login", "Enter a GitHub username")
            .at(treat::field!(CreateInviteForm.github_login))
            .into());
    }
    server_invite::Entity::insert(server_invite::ActiveModel {
        id: Set(ServerInviteId::new()),
        github_login: Set(login),
        invited_by_user_id: Set(Some(admin.user().id.clone())),
        accepted_user_id: Set(None),
        created_at: Set(Utc::now()),
        accepted_at: Set(None),
    })
    .on_conflict(
        OnConflict::column(server_invite::Column::GithubLogin)
            .update_columns([
                server_invite::Column::InvitedByUserId,
                server_invite::Column::AcceptedUserId,
                server_invite::Column::CreatedAt,
                server_invite::Column::AcceptedAt,
            ])
            .action_and_where(Expr::cust("server_invites.accepted_at IS NOT NULL"))
            .to_owned(),
    )
    .exec_without_returning(&state.db)
    .await
    .map_err(treat::Error::from)?;
    Err(treat::redirect_local(treat::href!("/admin/invites")).into())
}

/// Revokes a server invite (admin only), then shows `/admin/invites`.
#[treat::rpc(browser)]
pub async fn revoke_invite(
    state: &AppState,
    _admin: Extract<Admin>,
    form: ValidatedForm<RevokeInviteForm>,
) -> ActionResult<()> {
    server_invite::Entity::delete_by_id(form.into_inner().invite_id)
        .exec(&state.db)
        .await
        .map_err(treat::Error::from)?;
    Err(treat::redirect_local(treat::href!("/admin/invites")).into())
}
