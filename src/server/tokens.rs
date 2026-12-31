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
//!
//! After a restore from a backup ([`restore`](crate::server::restore)), a token that someone revoked in the meantime
//! would work again. So [`end_sign_ins`] moves all of them into `shelter_paused_tokens`, where no guard looks for one.
//! Only its owner ([`confirm_paused_tokens`]) or an operator (`token confirm`) moves one back. Until then, a request
//! with it hears why it is refused ([`refuse_paused`]).

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use clap::{Args, Subcommand};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr};
use sha2::Digest as _;
use shelter_proto::http::{DEVICE_SCOPE, error_code};
use shelter_proto::rest::EndedToken;
use treat::assets::sqlx;
use treat::axum::extract::{Request, State};
use treat::axum::http::{HeaderMap, StatusCode, header};
use treat::axum::middleware::Next;
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};
use treat::schema::issue as field_issue;
use treat::{FailureStatus, RequestContext};
use treat_auth::{
    ApiToken, ApiTokenKey, AuthStore as _, IssuedApiToken, NewApiToken, SqlStore, codes,
};

use crate::AppState;
use crate::server::auth::{Credential, SignedIn};
use crate::server::db;
use crate::server::device::CLIENT_NAME;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::git_http;
use crate::server::query::statement;
use crate::server::rest;
use crate::server::storage::Storage;
use crate::server::typeid::UserId;

pub(crate) const SCHEMA: &[&str] = &[
    // The access tokens that a restore paused: their rows in `treat_auth_api_tokens`.
    "CREATE TABLE IF NOT EXISTS shelter_paused_tokens (
         token_hash BLOB NOT NULL PRIMARY KEY,
         user_id TEXT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
         name TEXT NOT NULL,
         scopes TEXT NOT NULL,
         created_at INTEGER NOT NULL,
         expires_at INTEGER NOT NULL,
         token_version INTEGER NOT NULL,
         signup BLOB
     ) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS shelter_paused_tokens_user ON shelter_paused_tokens (user_id)",
];

/// The tables of treat-auth with what someone can sign in with who has it, and with sign-ins that are not finished.
pub(crate) const SIGN_INS: [&str; 10] = [
    "treat_auth_sessions",
    "treat_auth_device_codes",
    "treat_auth_email_tokens",
    "treat_auth_oidc_flows",
    "treat_auth_oidc_results",
    "treat_auth_passkey_ceremonies",
    "treat_auth_pending_authorizations",
    "treat_auth_authorization_codes",
    "treat_auth_refresh_tokens",
    "treat_auth_access_grants",
];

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
    let ended = ended.await.map(|revoked| EndedToken { revoked });
    rest::answer(ended.map_err(ApiError::internal)).unwrap_or_else(rest::error_response)
}

/// The paused tokens that would work once they are confirmed: not those of someone who is banned, or was since.
const PAUSED: &str = "FROM shelter_paused_tokens AS token
     JOIN treat_auth_accounts AS account ON account.user_id = token.user_id
         AND account.token_version = token.token_version AND NOT account.banned
     WHERE token.expires_at > ?1";

/// Ends all sign-ins in the database `txn`, which is from a backup, and pauses the access tokens. Gives how many of
/// these there are.
pub(crate) async fn end_sign_ins(txn: &impl ConnectionTrait) -> Result<u64, DbErr> {
    let columns =
        "token_hash, user_id, name, scopes, created_at, expires_at, token_version, signup";
    let pause = format!(
        "INSERT INTO shelter_paused_tokens ({columns}) SELECT {columns} FROM treat_auth_api_tokens
         WHERE user_id IN (SELECT id FROM users) ON CONFLICT DO NOTHING"
    );
    let paused = txn.execute_raw(statement(pause, [])).await?;
    let debug_tokens = ["treat_auth_api_tokens", "ci_debug_tokens"];
    for table in SIGN_INS.into_iter().chain(debug_tokens) {
        txn.execute_unprepared(&format!("DELETE FROM {table}"))
            .await?;
    }
    Ok(paused.rows_affected())
}

/// The paused tokens of `user` that they can confirm, the newest first.
pub(crate) async fn read_paused(
    storage: &Storage,
    user: &UserId,
) -> ApiResult<Vec<ApiTokenSummary>> {
    let sql = format!(
        "SELECT token.token_hash, token.name, token.created_at, token.expires_at {PAUSED}
         AND token.user_id = ?2 ORDER BY token.created_at DESC, token.token_hash"
    );
    let rows: Vec<(Vec<u8>, String, i64, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(now().cast_signed())
        .bind(user.as_str())
        .fetch_all(storage.pool())
        .await?;
    let summary = |(key, name, created, expires): (_, _, i64, i64)| ApiTokenSummary {
        key: hex::encode::<Vec<u8>>(key),
        name,
        created_at: from_seconds(created.unsigned_abs()),
        expires_at: from_seconds(expires.unsigned_abs()),
    };
    Ok(rows.into_iter().map(summary).collect())
}

/// Lets the paused token `key` of `user` work again, or all that they have. Gives how many that were.
async fn confirm(storage: &Storage, user: &UserId, key: Option<&ApiTokenKey>) -> ApiResult<u64> {
    let key = key.map(|key| key.as_bytes().to_vec());
    let mut tx = storage.write_tx().await?;
    let sql = format!(
        "INSERT INTO treat_auth_api_tokens
             (token_hash, user_id, name, scopes, created_at, expires_at, token_version, signup)
         SELECT token.token_hash, token.user_id, token.name, token.scopes, token.created_at, token.expires_at,
                token.token_version, token.signup {PAUSED}
             AND token.user_id = ?2 AND (?3 IS NULL OR token.token_hash = ?3)
         ON CONFLICT DO NOTHING"
    );
    let confirmed = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(now().cast_signed())
        .bind(user.as_str())
        .bind(&key)
        .execute(&mut *tx)
        .await?;
    drop_paused(&mut tx, user, key.as_deref()).await?;
    tx.commit().await?;
    Ok(confirmed.rows_affected())
}

/// Deletes the paused token `key` of `user`, or all that they have. Gives how many that were.
async fn drop_paused(
    tx: &mut treat::sqlite::WriteTx,
    user: &UserId,
    key: Option<&[u8]>,
) -> ApiResult<u64> {
    let dropped = sqlx::query(
        "DELETE FROM shelter_paused_tokens WHERE user_id = ?1 AND (?2 IS NULL OR token_hash = ?2)",
    )
    .bind(user.as_str())
    .bind(key)
    .execute(&mut **tx)
    .await?;
    Ok(dropped.rows_affected())
}

/// Tells a client with a paused token what is the matter, and where it can be confirmed on the server with the given
/// origin. Nothing depends on that: every guard takes the token for one that doesn't exist.
///
/// The answer is a `403`. After a `401`, Git deletes the token that it had stored.
pub async fn refuse_paused(
    State((storage, origin)): State<(Arc<Storage>, Arc<str>)>,
    request: Request,
    next: Next,
) -> Response {
    if !request.headers().contains_key(header::AUTHORIZATION) {
        return next.run(request).await;
    }
    let Credential::Token(key) = Credential::of(request.headers()) else {
        return next.run(request).await;
    };
    let sql = format!("SELECT EXISTS (SELECT 1 {PAUSED} AND token.token_hash = ?2)");
    let is_paused = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(now().cast_signed())
        .bind(&key.as_bytes()[..])
        .fetch_one(storage.pool())
        .await;
    if !is_paused.unwrap_or(false) {
        return next.run(request).await;
    }
    let message = format!(
        "This token is paused, as the server was restored from a backup. Confirm it at {origin}/settings."
    );
    let error = ApiError::new(StatusCode::FORBIDDEN, error_code::TOKEN_PAUSED, message);
    if git_http::is_git(&request) {
        git_http::plain_error(error.status, error.message)
    } else if request.uri().path().starts_with("/api/shelter/") {
        error.into_response()
    } else {
        rest::error_response(error)
    }
}

/// The access tokens of the signed-in user that wait for them since a restore, the newest first.
#[treat::rpc(browser)]
pub async fn paused_tokens(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> ApiResult<Vec<ApiTokenSummary>> {
    read_paused(state.registry.storage(), &signed_in.0.user().id).await
}

/// The form that confirms paused tokens.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct ConfirmTokensForm {
    /// The key of one. `None` confirms all.
    pub key: Option<String>,
}

/// Lets paused tokens of the signed-in user work again, and gives those that still wait. Like making a token, it fails
/// with `reauth-required` in a session that is not fresh.
#[treat::rpc(browser)]
pub async fn confirm_paused_tokens(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<ConfirmTokensForm>,
) -> ActionResult<Vec<ApiTokenSummary>> {
    if !signed_in.0.0.is_fresh() {
        return Err(treat::Error::public("sign in again to do this")
            .with_code(codes::REAUTH_REQUIRED)
            .with_status(FailureStatus::FORBIDDEN)
            .into());
    }
    let key = form.key.as_deref().map(parse_key).transpose();
    let key = key
        .map_err(|message| treat::Error::public(message).with_status(FailureStatus::BAD_REQUEST))?;
    let (storage, user) = (state.registry.storage(), &signed_in.0.user().id);
    confirm(storage, user, key.as_ref()).await?;
    Ok(read_paused(storage, user).await?)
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

/// Revokes the signed-in user's API token with the key `key`, also a paused one, and tells whether the user had it.
#[treat::rpc(browser)]
pub async fn revoke_api_token(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<RevokeApiTokenForm>,
) -> ActionResult<bool> {
    let key = parse_key(&form.key)
        .map_err(|message| treat::Error::public(message).with_status(FailureStatus::BAD_REQUEST))?;
    let user = signed_in.user();
    let was_paused = revoke_paused(state.registry.storage(), &user.id, &key).await?;
    Ok(state.auth.api_tokens().revoke(user, &key).await? || was_paused)
}

async fn revoke_paused(storage: &Storage, user: &UserId, key: &ApiTokenKey) -> ApiResult<bool> {
    let mut tx = storage.write_tx().await?;
    let dropped = drop_paused(&mut tx, user, Some(key.as_bytes())).await?;
    tx.commit().await?;
    Ok(dropped > 0)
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
    /// Lets a token of a user work again that a restore paused. Its user can do that in the web settings.
    Confirm {
        #[command(flatten)]
        user: UserArg,
        /// The token's key, as `token list` prints it.
        #[arg(required_unless_present = "all")]
        key: Option<String>,
        /// All paused tokens of the user.
        #[arg(long, conflicts_with = "key")]
        all: bool,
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
    let db = db::for_command(&storage).await?;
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
            let paused = read_paused(&storage, &user.id).await;
            let paused = paused.map_err(|err| anyhow::anyhow!(err.message))?;
            if tokens.is_empty() && paused.is_empty() {
                println!("{} has no API tokens", user.username);
            }
            let live = tokens.iter().map(|token| (token.into(), ""));
            for (token, note) in live.chain(paused.into_iter().map(|token| (token, "  paused"))) {
                println!(
                    "{}  {:?}  created {}  expires {}{note}",
                    token.key, token.name, token.created_at, token.expires_at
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
            let was_paused = revoke_paused(&storage, &user.id, &key).await;
            let was_paused = was_paused.map_err(|err| anyhow::anyhow!(err.message))?;
            anyhow::ensure!(
                removed || was_paused,
                "{} has no API token {key}",
                user.username
            );
            println!("Revoked API token {key} of {}", user.username);
        }
        TokenCommand::Confirm { user, key, .. } => {
            let user = find_user(&db, &user.login).await?;
            let key = key.as_deref().map(parse_key).transpose();
            let key = key.map_err(anyhow::Error::msg)?;
            let confirmed = confirm(&storage, &user.id, key.as_ref()).await;
            let confirmed = confirmed.map_err(|err| anyhow::anyhow!(err.message))?;
            anyhow::ensure!(confirmed > 0, "{} has no such paused token", user.username);
            println!(
                "API tokens of {} that work again: {confirmed}",
                user.username
            );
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
