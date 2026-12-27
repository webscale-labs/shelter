//! API tokens: the bearer tokens that `shl` sends (`Authorization: Bearer <token>`), which
//! [`ApiCaller`](crate::server::auth::ApiCaller) and
//! [`ProtocolCaller`](crate::server::auth::ProtocolCaller) accept.
//!
//! `treat-auth` keeps them in its auth store, only as SHA-256 hashes, each with its user's
//! token version: a ban or a password reset (which change it) ends them, as do their expiry
//! and a revocation; signing out of sessions does not. Two ways issue one:
//!
//! - the `SignedIn` RPCs [`api_tokens`], [`cli_sessions`], [`create_api_token`] (which needs a
//!   fresh session, else `reauth-required`), and [`revoke_api_token`], for the user's own tokens;
//! - the server subcommand `shelter-server token create --user <login> [--name N]`, with
//!   `token list --user <login>` and `token revoke --user <login> <key>`, for an operator.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use sea_orm::DatabaseConnection;
use sha2::Digest as _;
use shelter_proto::http::DEVICE_SCOPE;
use shelter_proto::rest::EndedToken;
use treat::axum::Json;
use treat::axum::http::HeaderMap;
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;
use treat::{FailureStatus, RequestContext};
use treat_auth::{ApiToken, ApiTokenKey, AuthStore as _, IssuedApiToken, NewApiToken, SqlStore};

use crate::AppState;
use crate::server::auth::{Credential, ShelterUsers, SignedIn};
use crate::server::db;
use crate::server::device::CLIENT_NAME;
use crate::server::entities::user;
use crate::server::error::ApiError;
use crate::server::rest;
use crate::server::storage::Storage;

/// The lifetime of a token that `token create` issues: `treat-auth`'s default for
/// [`ApiTokens::create`](treat_auth::ApiTokens::create), which the RPC uses.
const CLI_TOKEN_LIFETIME: Duration = Duration::from_secs(90 * 24 * 60 * 60);

const MAX_NAME_CHARS: usize = 100;

/// One live API token, without the token itself.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct ApiTokenSummary {
    /// The SHA-256 hash of the token, 64 lower-case hex digits: the handle to revoke it by.
    pub key: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl From<&ApiToken> for ApiTokenSummary {
    fn from(token: &ApiToken) -> Self {
        Self {
            key: token.key.to_string(),
            name: token.name.clone(),
            created_at: from_seconds(token.created),
            expires_at: from_seconds(token.expires),
        }
    }
}

/// A new API token: the token, shown this one time, and its summary.
#[treat::schema]
#[derive(Clone)]
pub struct CreatedApiToken {
    /// The bearer token. No later call gives it again.
    #[form(sensitive)]
    pub token: String,
    pub summary: ApiTokenSummary,
}

impl From<IssuedApiToken> for CreatedApiToken {
    fn from(issued: IssuedApiToken) -> Self {
        Self {
            summary: ApiTokenSummary::from(&issued.api_token),
            token: issued.token,
        }
    }
}

/// Live manually issued API tokens of the signed-in user, the oldest first.
#[treat::rpc(browser)]
pub async fn api_tokens(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<Vec<ApiTokenSummary>> {
    Ok(listed_tokens(state, &signed_in.0).await?.0)
}

/// Live device sign-ins created by `shl auth login`, the newest first.
#[treat::rpc]
pub async fn cli_sessions(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<Vec<ApiTokenSummary>> {
    let mut sessions = listed_tokens(state, &signed_in.0).await?.1;
    sessions.reverse();
    Ok(sessions)
}

/// The signed-in user's live tokens, the oldest first: manually issued ones, then device
/// sign-ins.
async fn listed_tokens(
    state: &AppState,
    signed_in: &SignedIn,
) -> treat::Result<(Vec<ApiTokenSummary>, Vec<ApiTokenSummary>)> {
    let tokens = state.auth.api_tokens().list(signed_in.user()).await?;
    let (sessions, manual): (Vec<_>, Vec<_>) =
        tokens.iter().partition(|token| is_device_sign_in(token));
    let summaries = |tokens: Vec<&ApiToken>| -> Vec<ApiTokenSummary> {
        tokens.into_iter().map(ApiTokenSummary::from).collect()
    };
    Ok((summaries(manual), summaries(sessions)))
}

/// Whether `shl auth login` made `token`, and not a user or an operator by hand.
fn is_device_sign_in(token: &ApiToken) -> bool {
    // Device login grants `api`; manually issued tokens have no scopes even if named Shelter CLI.
    token.name == CLIENT_NAME && token.scopes == [DEVICE_SCOPE]
}

/// `DELETE /api/v1/user/token` of `caller`: revokes the bearer token of `headers`, if
/// [`is_device_sign_in`]. Any other may be in use elsewhere.
pub async fn rest_end(state: &AppState, caller: &user::Model, headers: &HeaderMap) -> Response {
    let ended = async {
        let Credential::Token(key) = Credential::of(headers) else {
            return Ok(false);
        };
        let token = state.auth_runtime.tokens.api_token(&key, now()).await?;
        if !token.is_some_and(|token| is_device_sign_in(&token)) {
            return Ok(false);
        }
        state.auth.api_tokens().revoke(caller, &key).await
    };
    match ended.await {
        Ok(revoked) => Json(EndedToken { revoked }).into_response(),
        Err(err) => rest::error_response(ApiError::internal(err)),
    }
}

/// The form that creates an API token.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct CreateApiTokenForm {
    #[check(non_empty, max_chars(100))]
    pub name: String,
}

/// The form that revokes an API token by its key.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RevokeApiTokenForm {
    #[check(min_length(1))]
    pub key: String,
}

/// Creates an API token named `name` for the signed-in user. Its token is in this answer only.
/// A session that is not fresh fails with `reauth-required`.
#[treat::rpc(browser)]
pub async fn create_api_token(
    state: &AppState,
    request: &RequestContext,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<CreateApiTokenForm>,
) -> ActionResult<CreatedApiToken> {
    let form = form.into_inner();
    let name = token_name(&form.name).map_err(|message| {
        field_issue("bad_name", message).at(treat::field!(CreateApiTokenForm.name))
    })?;
    let issued = state
        .auth
        .api_tokens()
        .create(request, &signed_in.0.0, name, &[], None)
        .await?;
    Ok(issued.into())
}

/// Revokes the signed-in user's API token with the key `key`, and tells whether the user had it.
#[treat::rpc(browser)]
pub async fn revoke_api_token(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<RevokeApiTokenForm>,
) -> ActionResult<bool> {
    let key = parse_key(&form.key)
        .map_err(|message| treat::Error::public(message).with_status(FailureStatus::BAD_REQUEST))?;
    Ok(state
        .auth
        .api_tokens()
        .revoke(signed_in.user(), &key)
        .await?)
}

/// Manages the API tokens of a user.
#[derive(Args, Debug)]
pub struct TokenArgs {
    #[command(subcommand)]
    pub command: TokenCommand,
}

#[derive(Subcommand, Debug)]
pub enum TokenCommand {
    /// Creates an API token for a user who has signed in before, and prints it once. It lives
    /// 90 days.
    Create {
        #[command(flatten)]
        user: UserArg,
        /// A name to tell the token apart, such as the machine it is for.
        #[arg(long, default_value = "shl")]
        name: String,
    },
    /// Lists a user's live API tokens: key, name, creation, and end.
    List {
        #[command(flatten)]
        user: UserArg,
    },
    /// Revokes a user's API token by the key that `token list` prints.
    Revoke {
        #[command(flatten)]
        user: UserArg,
        /// The token's key: 64 hex digits.
        key: String,
    },
}

#[derive(Args, Debug)]
pub struct UserArg {
    /// The user's GitHub login (Shelter username), case-insensitive.
    #[arg(long = "user")]
    login: String,
}

/// Runs `shelter-server token …` on the database of `storage`.
pub async fn run(storage: Arc<Storage>, args: TokenArgs) -> anyhow::Result<()> {
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    treat_auth::Auth::<ShelterUsers>::migrate(storage.pool()).await?;
    let store = SqlStore::new(storage.pool().clone());
    match args.command {
        TokenCommand::Create { user, name } => {
            let user = find_user(&db, &user.login).await?;
            let name = token_name(&name).map_err(anyhow::Error::msg)?;
            let issued = issue(&store, &user, name, now()).await?;
            let summary = ApiTokenSummary::from(&issued.api_token);
            eprintln!(
                "Created API token {} ({:?}) for {}, valid until {}. It is shown only this once:",
                summary.key, summary.name, user.username, summary.expires_at
            );
            println!("{}", issued.token);
        }
        TokenCommand::List { user } => {
            let user = find_user(&db, &user.login).await?;
            let tokens = store
                .api_tokens(user.id.as_ref(), now())
                .await
                .map_err(|err| anyhow::anyhow!("failed to list API tokens: {err}"))?;
            if tokens.is_empty() {
                println!("{} has no API tokens", user.username);
            }
            for token in &tokens {
                let summary = ApiTokenSummary::from(token);
                println!(
                    "{}  {:?}  created {}  expires {}",
                    summary.key, summary.name, summary.created_at, summary.expires_at
                );
            }
        }
        TokenCommand::Revoke { user, key } => {
            let user = find_user(&db, &user.login).await?;
            let key = parse_key(&key).map_err(anyhow::Error::msg)?;
            let removed = store
                .remove_api_token(user.id.as_ref(), &key)
                .await
                .map_err(|err| anyhow::anyhow!("failed to revoke the API token: {err}"))?;
            anyhow::ensure!(removed, "{} has no API token {key}", user.username);
            println!("Revoked API token {key} of {}", user.username);
        }
    }
    Ok(())
}

/// Issues an API token for `user` named `name` at `now` (seconds since the Unix epoch), as
/// [`ApiTokens::create`](treat_auth::ApiTokens::create) does for a fresh session: a random
/// 256-bit token whose SHA-256 hash the store keeps with the user's current session version.
/// The user needs an account in the auth store (they signed in before) without a ban.
pub async fn issue(
    store: &SqlStore,
    user: &user::Model,
    name: &str,
    now: u64,
) -> anyhow::Result<IssuedApiToken> {
    let user_id = user.id.as_ref();
    let version = store
        .session_version(user_id)
        .await
        .map_err(|err| anyhow::anyhow!("failed to read the auth account: {err}"))?
        .with_context(|| {
            format!(
                "{} has never signed in, or is banned: tokens need an auth account",
                user.username
            )
        })?;
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).context("random token failed")?;
    let token = hex::encode(bytes);
    let key = token_key(&token);
    let expires = now.saturating_add(CLI_TOKEN_LIFETIME.as_secs());
    let added = store
        .add_api_token(NewApiToken {
            key,
            user: user_id,
            name,
            scopes: &[],
            created: now,
            expires,
            signup: None,
            session_version: version,
        })
        .await
        .map_err(|err| anyhow::anyhow!("failed to add the API token: {err}"))?;
    anyhow::ensure!(
        added,
        "{}'s auth account changed while the token was issued; try again",
        user.username
    );
    Ok(IssuedApiToken {
        token,
        api_token: ApiToken {
            key,
            user: user_id.to_owned(),
            name: name.to_owned(),
            scopes: Vec::new(),
            created: now,
            expires,
            signup: None,
        },
    })
}

/// The user whose username is `login`, compared case-insensitively, with an optional `@`. A
/// login that matches several users fails instead of picking one.
pub(crate) async fn find_user(db: &DatabaseConnection, login: &str) -> anyhow::Result<user::Model> {
    let login = login.trim().trim_start_matches('@');
    let users = user::Entity::find_by_username_ci(login).all(db).await?;
    match <[_; 1]>::try_from(users) {
        Ok([user]) => Ok(user),
        Err(users) if users.is_empty() => anyhow::bail!("no user {login}"),
        Err(users) => {
            let names: Vec<&str> = users.iter().map(|user| user.username.as_str()).collect();
            anyhow::bail!(
                "{login} matches several users ({}); rename one of them first",
                names.join(", ")
            )
        }
    }
}

fn token_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("a token name cannot be empty".to_owned());
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!(
            "a token name has at most {MAX_NAME_CHARS} characters"
        ));
    }
    Ok(name)
}

fn parse_key(key: &str) -> Result<ApiTokenKey, String> {
    key.trim()
        .parse()
        .map_err(|_| format!("invalid API token key {key:?}: expected 64 hex digits"))
}

/// Seconds since the Unix epoch, as the auth store counts time.
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// The time of an auth store timestamp; one past chrono's range saturates to its maximum.
pub(crate) fn from_seconds(seconds: u64) -> DateTime<Utc> {
    i64::try_from(seconds)
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// The key the auth store files the API token `token` under: its SHA-256 hash.
pub(crate) fn token_key(token: &str) -> ApiTokenKey {
    ApiTokenKey::from_bytes(sha2::Sha256::digest(token.as_bytes()).into())
}
