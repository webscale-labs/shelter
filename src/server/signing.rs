//! Verification of commit signatures against the SSH keys users register
//! ([`signing_keys`](crate::server::signing_keys)) and the keys this server signs with
//! ([`server_signing`](crate::server::server_signing)).
//!
//! Only SSH signatures verify: jj's `ssh` signing backend and `git -c gpg.format=ssh` put an
//! armored sshsig (`-----BEGIN SSH SIGNATURE-----`, namespace `git`) in the commit's `gpgsig`
//! header, over the commit object without that header. A signature is
//! [`CommitSignature::Verified`] when it is cryptographically valid for the commit and the key
//! inside it is registered to a user who is not banned; that user is the signer. The committer's
//! name and email play no part. OpenPGP and X.509 signatures, malformed ones, other namespaces,
//! and keys nobody (active) registered are [`CommitSignature::Unverified`]. A valid signature by
//! a key of this server that is not revoked is [`CommitSignature::ServerKey`], which counts for
//! nothing until [`server_signing::settle`](crate::server::server_signing::settle) finds that
//! those whose work the commit is still count, and makes it [`CommitSignature::Server`]. A
//! project may accept that or not (`trunk_merge_server_signed`).
//!
//! A [`KeyRing`] is a snapshot of the registered keys, loaded once per request
//! ([`KeyRing::load`]) and then used for any number of commits. Bans live in treat-auth's
//! `treat_auth_accounts.banned` (not on `users`): the keys of a banned user are left out, so a
//! ban turns that user's signatures unverified until an unban.
//!
//! [`verify_commits`] verifies the commits of a request away from the async threads. Whether a
//! signature is valid never changes, so the server remembers it; whose key it is, and whether that
//! counts, is looked up in the ring every time.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use futures::{StreamExt as _, TryStreamExt as _};
use jj_lib::backend::SecureSig;
use lru::LruCache;
use parking_lot::Mutex;
use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DbErr, EntityTrait as _, FromQueryResult, QueryFilter as _,
    QuerySelect as _, Statement,
};
use ssh_key::{Fingerprint, HashAlg, PublicKey, SshSig};
use tokio::sync::Semaphore;
use treat::axum::http::StatusCode;

use crate::server::entities::server_signing_key;
use crate::server::error::{ApiError, ApiResult};
use crate::server::server_signing::{Original, ServerSigned};
use crate::server::typeid::{SigningKeyId, UserId};

/// The sshsig namespace of Git (and jj) commit signatures.
pub(crate) const GIT_NAMESPACE: &str = "git";

const SSH_ARMOR: &str = "-----BEGIN SSH SIGNATURE-----";

/// What the signature of a commit proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitSignature {
    /// The commit has no signature.
    Unsigned,
    /// The commit has a signature that does not verify: not SSH, malformed, of another
    /// namespace, not over this commit, or made by a key no active user registered.
    Unverified,
    /// A valid signature by a registered key.
    Verified(Signer),
    /// A valid signature by a key of this server, before
    /// [`server_signing::settle`](crate::server::server_signing::settle) decides whether it
    /// counts. Until then it doesn't.
    ServerKey,
    /// A signature by this server that counts, with what its records say.
    Server(ServerSigned),
}

impl CommitSignature {
    /// Whether the signature counts as verified in a project that accepts the server's
    /// signatures (`server_signed`) or only those of users.
    pub fn is_accepted(&self, server_signed: bool) -> bool {
        match self {
            Self::Verified(_) => true,
            Self::Server(_) => server_signed,
            Self::Unsigned | Self::Unverified | Self::ServerKey => false,
        }
    }

    /// The username of the user whose key made the signature.
    pub fn signer(&self) -> Option<&str> {
        match self {
            Self::Verified(signer) => Some(&signer.username),
            _ => None,
        }
    }

    /// What this server recorded of the commit, when its signature counts.
    pub fn by_server(&self) -> Option<&ServerSigned> {
        match self {
            Self::Server(signed) => Some(signed),
            _ => None,
        }
    }

    /// Whose work the commit is, to record for a commit that replaces it.
    pub fn originals(&self) -> Vec<Original> {
        match self {
            Self::Verified(signer) => vec![Original {
                user_id: signer.user_id.clone(),
                key: Some(signer.fingerprint.clone()),
                elsewhere: false,
            }],
            Self::Server(signed) => signed.originals.clone(),
            Self::Unsigned | Self::Unverified | Self::ServerKey => Vec::new(),
        }
    }
}

/// A registered key and its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signer {
    pub key_id: SigningKeyId,
    /// The SHA-256 fingerprint of the key.
    pub fingerprint: String,
    pub user_id: UserId,
    pub username: String,
}

/// The signing keys of active (not banned) users and of this server, by SHA-256 fingerprint
/// (`SHA256:...`).
#[derive(Clone, Debug, Default)]
pub struct KeyRing(Arc<Keys>);

#[derive(Debug, Default)]
struct Keys {
    keys: HashMap<String, Signer>,
    server_keys: HashSet<String>,
}

#[derive(FromQueryResult)]
struct KeyRow {
    id: SigningKeyId,
    user_id: UserId,
    username: String,
    fingerprint: String,
}

impl KeyRing {
    /// The registered keys of every user without a ban, and the server's keys that are not
    /// revoked.
    pub async fn load<C: ConnectionTrait>(db: &C) -> Result<KeyRing, DbErr> {
        let rows = KeyRow::find_by_statement(Statement::from_string(
            db.get_database_backend(),
            "SELECT k.id, k.user_id, u.username, k.fingerprint
             FROM signing_keys k JOIN users u ON u.id = k.user_id
             WHERE NOT EXISTS (
                 SELECT 1 FROM treat_auth_accounts a WHERE a.user_id = k.user_id AND a.banned
             )",
        ))
        .all(db)
        .await?;
        let keys = rows
            .into_iter()
            .map(|row| {
                (
                    row.fingerprint.clone(),
                    Signer {
                        key_id: row.id,
                        fingerprint: row.fingerprint,
                        user_id: row.user_id,
                        username: row.username,
                    },
                )
            })
            .collect();
        let server_keys = server_signing_key::Entity::find()
            .select_only()
            .column(server_signing_key::Column::Fingerprint)
            .filter(server_signing_key::Column::RevokedAt.is_null())
            .into_tuple::<String>()
            .all(db)
            .await?
            .into_iter()
            .collect();
        Ok(KeyRing(Arc::new(Keys { keys, server_keys })))
    }

    /// Whether `fingerprint` is a registered key of the user `user_id`, who is not banned.
    pub fn accepts(&self, fingerprint: &str, user_id: &UserId) -> bool {
        self.0
            .keys
            .get(fingerprint)
            .is_some_and(|signer| signer.user_id == *user_id)
    }

    /// What a valid signature by the key `fingerprint` proves; `None` if the ring doesn't have it.
    fn known(&self, fingerprint: &str) -> Option<CommitSignature> {
        if self.0.server_keys.contains(fingerprint) {
            return Some(CommitSignature::ServerKey);
        }
        let signer = self.0.keys.get(fingerprint)?;
        Some(CommitSignature::Verified(signer.clone()))
    }

    /// Verifies the signature `sig` (the `gpgsig` header's value) over `data` (the commit
    /// without that header), as [`shelter_proto::git::commit_signature`] splits a commit and
    /// jj's `SecureSig` holds them.
    #[cfg(test)]
    pub fn verify(&self, data: &[u8], sig: &[u8]) -> CommitSignature {
        self.check(data, sig)
            .and_then(|checked| checked.signature(self))
            .unwrap_or(CommitSignature::Unverified)
    }

    /// What the cryptography says of the signature `sig` over `data`; `None` if it is no SSH
    /// signature of a commit, or by a key that the ring doesn't have, which needs no cryptography.
    fn check(&self, data: &[u8], sig: &[u8]) -> Option<Checked> {
        let text = std::str::from_utf8(sig).ok()?.trim();
        if !text.starts_with(SSH_ARMOR) {
            return None;
        }
        let signature = SshSig::from_pem(text).ok()?;
        if signature.namespace() != GIT_NAMESPACE {
            return None;
        }
        let key = signature.public_key();
        let Fingerprint::Sha256(fingerprint) = key.fingerprint(HashAlg::Sha256) else {
            return None;
        };
        self.known(&Fingerprint::Sha256(fingerprint).to_string())?;
        let valid = PublicKey::new(key.clone(), "")
            .verify(GIT_NAMESPACE, data, &signature)
            .is_ok();
        Some(Checked { fingerprint, valid })
    }

    /// Verifies the signature of the raw Git commit object `payload` (as
    /// `Project::read_payload` gives it). A payload that does not parse is
    /// [`CommitSignature::Unverified`].
    #[cfg(test)]
    pub fn verify_payload(&self, payload: &[u8]) -> CommitSignature {
        match shelter_proto::git::commit_signature(payload) {
            Ok(None) => CommitSignature::Unsigned,
            Ok(Some((data, sig))) => self.verify(&data, &sig),
            Err(_) => CommitSignature::Unverified,
        }
    }
}

/// Whether a signature is valid, and the SHA-256 fingerprint of the key that made it.
#[derive(Clone, Copy)]
struct Checked {
    fingerprint: [u8; 32],
    valid: bool,
}

impl Checked {
    fn signature(self, keys: &KeyRing) -> Option<CommitSignature> {
        if !self.valid {
            return None;
        }
        keys.known(&Fingerprint::Sha256(self.fingerprint).to_string())
    }
}

/// How many signatures the server remembers a [`Checked`] of, at under 200 bytes each.
const MAX_CHECKED: NonZeroUsize = NonZeroUsize::new(100_000).unwrap();

/// By [`content_key`].
static CHECKED: LazyLock<Mutex<LruCache<ContentKey, Checked>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(MAX_CHECKED)));

type ContentKey = [u8; 32];

/// The hash of the signed bytes and the signature.
fn content_key(sig: &SecureSig) -> ContentKey {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&(sig.data.len() as u64).to_le_bytes());
    hasher.update(&sig.data);
    hasher.update(&sig.sig);
    hasher.finalize().into()
}

/// Half of the cores verify signatures at most.
static VERIFIERS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(verifiers()));

fn verifiers() -> usize {
    std::thread::available_parallelism().map_or(1, |cores| (cores.get() / 2).max(1))
}

/// Signatures that one blocking task verifies: at most 50 ms of work.
const BATCH: usize = 64;

/// How long one [`verify_commits`] may take. What it verified until then is kept, so that the next
/// one gets further.
const VERIFY_LIMIT: Duration = Duration::from_secs(30);

/// Verifies the signatures of commits, jj's optional `SecureSig` of each, in their order. It fails
/// with `503 timeout` after [`VERIFY_LIMIT`].
///
/// [`CommitSignature::ServerKey`] still needs
/// [`server_signing::settle`](crate::server::server_signing::settle).
pub(crate) async fn verify_commits<'a>(
    keys: &KeyRing,
    commits: impl IntoIterator<Item = Option<&'a SecureSig>>,
) -> ApiResult<Vec<CommitSignature>> {
    let mut signatures = Vec::new();
    let mut unchecked = Vec::new();
    for sig in commits {
        let Some(sig) = sig else {
            signatures.push(CommitSignature::Unsigned);
            continue;
        };
        let content = content_key(sig);
        let checked = CHECKED.lock().get(&content).copied();
        let known = checked.and_then(|checked| checked.signature(keys));
        if checked.is_none() {
            unchecked.push((signatures.len(), content, sig.clone()));
        }
        signatures.push(known.unwrap_or(CommitSignature::Unverified));
    }
    if unchecked.is_empty() {
        return Ok(signatures);
    }
    let mut batches = Vec::with_capacity(unchecked.len().div_ceil(BATCH));
    let mut unchecked = unchecked.into_iter().peekable();
    while unchecked.peek().is_some() {
        batches.push(unchecked.by_ref().take(BATCH).collect::<Vec<_>>());
    }
    let verified = futures::stream::iter(batches)
        .map(|batch| verify_batch(keys.clone(), batch))
        .buffer_unordered(verifiers())
        .try_concat();
    let verified = tokio::time::timeout(VERIFY_LIMIT, verified).await;
    let verified = verified.map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timeout",
            "verifying the signatures of the commits took too long; try again",
        )
    })??;
    for (index, signature) in verified {
        signatures[index] = signature;
    }
    Ok(signatures)
}

/// Verifies `batch` on a blocking thread, and remembers what it finds out.
async fn verify_batch(
    keys: KeyRing,
    batch: Vec<(usize, ContentKey, SecureSig)>,
) -> ApiResult<Vec<(usize, CommitSignature)>> {
    let permit = VERIFIERS.acquire().await.map_err(ApiError::internal)?;
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut found = Vec::with_capacity(batch.len());
        let mut verified = Vec::with_capacity(batch.len());
        for (index, content, sig) in batch {
            if let Some(checked) = keys.check(&sig.data, &sig.sig) {
                if let Some(signature) = checked.signature(&keys) {
                    verified.push((index, signature));
                }
                found.push((content, checked));
            }
        }
        let mut cache = CHECKED.lock();
        for (content, checked) in found {
            cache.put(content, checked);
        }
        verified
    });
    verified.await.map_err(ApiError::internal)
}
