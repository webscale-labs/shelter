//! The SSH signing keys of users: the keys whose commit signatures
//! [`KeyRing`](crate::server::signing::KeyRing) verifies.
//!
//! A user manages their own keys through
//!
//! - the `SignedIn` RPCs [`signing_keys`], [`add_signing_key`] (which needs a fresh session, else
//!   `reauth-required`, as creating an API token does), and [`remove_signing_key`] (the account
//!   settings page), and
//! - the REST API for `shl` ([`ApiCaller`](crate::server::auth::ApiCaller): a session or a
//!   bearer token), with `{code, message}` errors like [`crate::server::rest`]:
//!
//! | Request | Answer |
//! | --- | --- |
//! | `GET /api/v1/user/signing-keys` | `200`, the caller's keys, oldest first |
//! | `POST /api/v1/user/signing-keys` `{"title"?, "public_key"}` | `201`, the new key; `400 bad_key`, `400 bad_title`, `409 key_exists`, `409 too_many_keys` |
//! | `DELETE /api/v1/user/signing-keys/{id}` | `204`; `404 not_found` |
//!
//! A key is one OpenSSH public key line, `<algorithm> <base64> [comment]`, of the algorithms
//! [`ALLOWED_ALGORITHMS`] (RSA of 2048 to 4096 bits, the sizes the verifier accepts). It is
//! stored without its comment, and
//! its title defaults to the comment, else the algorithm. A key belongs to one user: its
//! SHA-256 fingerprint is unique across the server (`key_exists`). A user has at most
//! [`MAX_KEYS_PER_USER`] keys.

use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DbErr, EntityTrait as _, PaginatorTrait as _,
    QueryFilter as _, QueryOrder as _, Set, SqlErr,
};
use serde::{Deserialize, Serialize};
use ssh_key::{Algorithm, EcdsaCurve, HashAlg, PublicKey};
use treat::axum::Json;
use treat::axum::body::Body;
use treat::axum::http::StatusCode;
use treat::axum::response::{IntoResponse as _, Response};
use treat::extract::Extract;
use treat::form::{ActionResult, ValidatedForm};

use crate::AppState;
use crate::server::api;
use crate::server::auth::SignedIn;
use crate::server::entities::{signing_key, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads;
use crate::server::rest;
use crate::server::typeid::SigningKeyId;

/// Most signing keys one user may have.
pub const MAX_KEYS_PER_USER: u64 = 50;

/// Longest key title, in characters.
pub const MAX_TITLE_CHARS: usize = 100;

/// The OpenSSH algorithm names a signing key may have.
pub const ALLOWED_ALGORITHMS: [&str; 6] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ssh-rsa",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// Fewest bits of an RSA key's modulus.
const MIN_RSA_BITS: usize = 2048;

/// Most bits of an RSA key's modulus: the `rsa` crate refuses larger moduli when verifying, so a
/// larger key would register but never verify.
const MAX_RSA_BITS: usize = 4096;

/// A registered signing key.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigningKeySummary {
    pub id: String,
    pub title: String,
    /// The OpenSSH algorithm name, such as `ssh-ed25519`.
    pub key_type: String,
    /// `SHA256:<unpadded base64>`, as `ssh-keygen -l` prints it.
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
}

impl From<signing_key::Model> for SigningKeySummary {
    fn from(model: signing_key::Model) -> Self {
        Self {
            id: model.id.into_string(),
            title: model.title,
            key_type: model.key_type,
            fingerprint: model.fingerprint,
            created_at: model.created_at,
        }
    }
}

/// [`SigningKeySummary`] on the REST API: snake_case, `created_at` in RFC 3339.
#[derive(Serialize)]
struct RestSigningKey<'a> {
    id: &'a str,
    title: &'a str,
    key_type: &'a str,
    fingerprint: &'a str,
    created_at: String,
}

impl<'a> From<&'a SigningKeySummary> for RestSigningKey<'a> {
    fn from(summary: &'a SigningKeySummary) -> Self {
        Self {
            id: &summary.id,
            title: &summary.title,
            key_type: &summary.key_type,
            fingerprint: &summary.fingerprint,
            created_at: summary.created_at.to_rfc3339(),
        }
    }
}

/// Form payload for registering a signing key.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct AddSigningKeyForm {
    /// Empty for the key's comment, else its algorithm.
    pub title: String,
    #[check(min_length(1))]
    pub public_key: String,
}

/// Form payload for removing a signing key.
#[treat::schema]
#[derive(Clone, Debug)]
pub struct RemoveSigningKeyForm {
    #[check(min_length(1))]
    pub id: String,
}

/// The signing keys of the signed-in user, the oldest first.
#[treat::rpc(browser)]
pub async fn signing_keys(
    state: &AppState,
    signed_in: Extract<SignedIn>,
) -> treat::Result<Vec<SigningKeySummary>> {
    list(state, signed_in.0.0.user()).await.map_err(rpc_error)
}

/// Registers a signing key for the signed-in user. A session that is not fresh fails with
/// `reauth-required`: a stale or hijacked session must not bind a key to the account.
#[treat::rpc(browser)]
pub async fn add_signing_key(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<AddSigningKeyForm>,
) -> ActionResult<SigningKeySummary> {
    let session = &signed_in.0.0;
    if !session.is_fresh() {
        return Err(treat::Error::public("sign in again to add a signing key")
            .with_code(treat_auth::codes::REAUTH_REQUIRED)
            .with_status(treat::FailureStatus::FORBIDDEN)
            .into());
    }
    let form = form.into_inner();
    Ok(add(state, session.user(), &form.title, &form.public_key)
        .await
        .map_err(rpc_error)?)
}

/// Removes the signed-in user's signing key `id`, and tells whether the user had it.
#[treat::rpc(browser)]
pub async fn remove_signing_key(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    form: ValidatedForm<RemoveSigningKeyForm>,
) -> ActionResult<bool> {
    Ok(remove(state, signed_in.0.0.user(), &form.into_inner().id)
        .await
        .map_err(rpc_error)?)
}

/// The Treat error of a signing key call, with kebab-case codes.
fn rpc_error(err: ApiError) -> treat::Error {
    const CODES: [(&str, treat::ErrorCode); 4] = [
        ("bad_key", treat::ErrorCode::new("bad-key")),
        ("bad_title", treat::ErrorCode::new("bad-title")),
        ("key_exists", treat::ErrorCode::new("key-exists")),
        ("too_many_keys", treat::ErrorCode::new("too-many-keys")),
    ];
    let code = CODES
        .iter()
        .find(|(code, _)| *code == err.code)
        .map(|(_, code)| *code);
    let error = reads::rpc_error(err);
    match code {
        Some(code) => error.with_code(code),
        None => error,
    }
}

/// `GET /api/v1/user/signing-keys` by `caller`.
pub async fn rest_list(state: &AppState, caller: &user::Model) -> Response {
    match list(state, caller).await {
        Ok(keys) => {
            let keys: Vec<RestSigningKey<'_>> = keys.iter().map(RestSigningKey::from).collect();
            Json(keys).into_response()
        }
        Err(err) => rest::error_response(err),
    }
}

/// The JSON body of `POST /api/v1/user/signing-keys`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    #[serde(default)]
    title: String,
    public_key: String,
}

/// `POST /api/v1/user/signing-keys` by `caller`, with a JSON body `{"title"?, "public_key"}`.
pub async fn rest_add(state: &AppState, caller: &user::Model, body: Body) -> Response {
    let result = async {
        let bytes = api::read_body(body, rest::MAX_JSON_BODY).await?;
        let body: AddBody = serde_json::from_slice(&bytes).map_err(|err| {
            ApiError::bad_request("bad_json", format!("invalid request body: {err}"))
        })?;
        add(state, caller, &body.title, &body.public_key).await
    }
    .await;
    match result {
        Ok(key) => (StatusCode::CREATED, Json(RestSigningKey::from(&key))).into_response(),
        Err(err) => rest::error_response(err),
    }
}

/// `DELETE /api/v1/user/signing-keys/{id}` by `caller`.
pub async fn rest_delete(state: &AppState, caller: &user::Model, id: &str) -> Response {
    match remove(state, caller, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => rest::error_response(not_found(id)),
        Err(err) => rest::error_response(err),
    }
}

fn not_found(id: &str) -> ApiError {
    ApiError::not_found("not_found", format!("no signing key {id}"))
}

fn db_err(err: DbErr) -> ApiError {
    ApiError::internal(format!("database error: {err}"))
}

/// The keys of `user`, the oldest first.
pub async fn list(state: &AppState, user: &user::Model) -> ApiResult<Vec<SigningKeySummary>> {
    let keys = signing_key::Entity::find()
        .filter(signing_key::Column::UserId.eq(user.id.clone()))
        .order_by_asc(signing_key::Column::CreatedAt)
        .order_by_asc(signing_key::Column::Id)
        .all(&state.db)
        .await
        .map_err(db_err)?;
    Ok(keys.into_iter().map(SigningKeySummary::from).collect())
}

/// Registers the OpenSSH public key `public_key` for `user`, titled `title` (see the module
/// documentation for the rules).
pub async fn add(
    state: &AppState,
    user: &user::Model,
    title: &str,
    public_key: &str,
) -> ApiResult<SigningKeySummary> {
    let key = parse_public_key(public_key)
        .map_err(|message| ApiError::bad_request("bad_key", message))?;
    let title = key_title(title, &key)?;
    let count = signing_key::Entity::find()
        .filter(signing_key::Column::UserId.eq(user.id.clone()))
        .count(&state.db)
        .await
        .map_err(db_err)?;
    if count >= MAX_KEYS_PER_USER {
        return Err(ApiError::conflict(
            "too_many_keys",
            format!("a user has at most {MAX_KEYS_PER_USER} signing keys"),
        ));
    }
    let exists = || {
        ApiError::conflict(
            "key_exists",
            format!("the key {} is already registered", key.fingerprint),
        )
    };
    if signing_key::Entity::find()
        .filter(signing_key::Column::Fingerprint.eq(key.fingerprint.as_str()))
        .one(&state.db)
        .await
        .map_err(db_err)?
        .is_some()
    {
        return Err(exists());
    }
    let inserted = signing_key::ActiveModel {
        id: Set(SigningKeyId::new()),
        user_id: Set(user.id.clone()),
        title: Set(title),
        key_type: Set(key.key_type.clone()),
        public_key: Set(key.public_key.clone()),
        fingerprint: Set(key.fingerprint.clone()),
        created_at: Set(Utc::now()),
    }
    .insert(&state.db)
    .await
    .map_err(|err| {
        // Another request registered the key in between.
        if matches!(err.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) {
            exists()
        } else {
            db_err(err)
        }
    })?;
    Ok(inserted.into())
}

/// Removes `user`'s key `id`, and tells whether the user had it. An ID that is not a signing
/// key ID names no key.
pub async fn remove(state: &AppState, user: &user::Model, id: &str) -> ApiResult<bool> {
    let Ok(id) = SigningKeyId::parse(id.trim()) else {
        return Ok(false);
    };
    let deleted = signing_key::Entity::delete_many()
        .filter(signing_key::Column::Id.eq(id))
        .filter(signing_key::Column::UserId.eq(user.id.clone()))
        .exec(&state.db)
        .await
        .map_err(db_err)?;
    Ok(deleted.rows_affected > 0)
}

/// A public key as [`parse_public_key`] accepts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedKey {
    /// The OpenSSH algorithm name.
    pub key_type: String,
    /// `<algorithm> <base64>`, without the comment.
    pub public_key: String,
    /// `SHA256:<unpadded base64>`.
    pub fingerprint: String,
    /// The comment of the line, trimmed; empty when it has none.
    pub comment: String,
}

/// Parses one OpenSSH public key line of an allowed algorithm; the error is a message for the
/// user.
pub fn parse_public_key(text: &str) -> Result<ParsedKey, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("the public key is empty".to_owned());
    }
    if text.contains(['\n', '\r']) {
        return Err("a signing key is one public key line".to_owned());
    }
    let key = PublicKey::from_openssh(text).map_err(|err| {
        format!("not an OpenSSH public key ({err}); paste the line of a .pub file")
    })?;
    let algorithm = key.algorithm();
    let allowed = match &algorithm {
        Algorithm::Ed25519 | Algorithm::SkEd25519 | Algorithm::SkEcdsaSha2NistP256 => true,
        Algorithm::Ecdsa { curve } => matches!(curve, EcdsaCurve::NistP256 | EcdsaCurve::NistP384),
        Algorithm::Rsa { .. } => {
            let bits = key.key_data().rsa().map_or(0, |rsa| {
                rsa.n.as_positive_bytes().map_or(0, |bytes| {
                    bytes
                        .first()
                        .map_or(0, |first| bytes.len() * 8 - first.leading_zeros() as usize)
                })
            });
            if !(MIN_RSA_BITS..=MAX_RSA_BITS).contains(&bits) {
                return Err(format!(
                    "an RSA signing key needs {MIN_RSA_BITS} to {MAX_RSA_BITS} bits, this one \
                     has {bits}"
                ));
            }
            true
        }
        _ => false,
    };
    if !allowed {
        return Err(format!(
            "{} keys cannot sign commits here; use one of {}",
            algorithm.as_str(),
            ALLOWED_ALGORITHMS.join(", ")
        ));
    }
    let bare = PublicKey::new(key.key_data().clone(), "");
    let public_key = bare
        .to_openssh()
        .map_err(|err| format!("the key cannot be encoded: {err}"))?
        .trim()
        .to_owned();
    Ok(ParsedKey {
        key_type: algorithm.as_str().to_owned(),
        public_key,
        fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
        comment: key.comment().trim().to_owned(),
    })
}

/// The title of `key`: `title` trimmed, else the key's comment (cut to [`MAX_TITLE_CHARS`]),
/// else its algorithm. A given title over [`MAX_TITLE_CHARS`] is `bad_title`.
fn key_title(title: &str, key: &ParsedKey) -> ApiResult<String> {
    let title = title.trim();
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(ApiError::bad_request(
            "bad_title",
            format!("a key title has at most {MAX_TITLE_CHARS} characters"),
        ));
    }
    if !title.is_empty() {
        return Ok(title.to_owned());
    }
    let fallback = if key.comment.is_empty() {
        &key.key_type
    } else {
        &key.comment
    };
    Ok(fallback.chars().take(MAX_TITLE_CHARS).collect())
}
