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

use std::collections::{HashMap, HashSet};

use sea_orm::{
    ColumnTrait as _, ConnectionTrait, DbErr, EntityTrait as _, FromQueryResult, QueryFilter as _,
    QuerySelect as _, Statement,
};
use ssh_key::{HashAlg, PublicKey, SshSig};

use crate::server::entities::server_signing_key;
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
pub struct KeyRing {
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
        Ok(KeyRing { keys, server_keys })
    }

    /// Whether signatures of the server's key `fingerprint` verify.
    pub fn trusts_server_key(&self, fingerprint: &str) -> bool {
        self.server_keys.contains(fingerprint)
    }

    /// Whether `fingerprint` is a registered key of the user `user_id`, who is not banned.
    pub fn accepts(&self, fingerprint: &str, user_id: &UserId) -> bool {
        self.keys
            .get(fingerprint)
            .is_some_and(|signer| signer.user_id == *user_id)
    }

    /// Verifies the signature `sig` (the `gpgsig` header's value) over `data` (the commit
    /// without that header), as [`shelter_proto::git::commit_signature`] splits a commit and
    /// jj's `SecureSig` holds them.
    pub fn verify(&self, data: &[u8], sig: &[u8]) -> CommitSignature {
        self.known_signature(data, sig)
            .unwrap_or(CommitSignature::Unverified)
    }

    /// The signature `sig` over `data` if it is valid and a key of the ring made it.
    fn known_signature(&self, data: &[u8], sig: &[u8]) -> Option<CommitSignature> {
        let text = std::str::from_utf8(sig).ok()?.trim();
        if !text.starts_with(SSH_ARMOR) {
            return None;
        }
        let signature = SshSig::from_pem(text).ok()?;
        if signature.namespace() != GIT_NAMESPACE {
            return None;
        }
        let key = signature.public_key();
        // Unknown keys need no cryptography.
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        let known = if self.server_keys.contains(&fingerprint) {
            CommitSignature::ServerKey
        } else {
            CommitSignature::Verified(self.keys.get(&fingerprint)?.clone())
        };
        PublicKey::new(key.clone(), "")
            .verify(GIT_NAMESPACE, data, &signature)
            .ok()?;
        Some(known)
    }

    /// Verifies the signature of the raw Git commit object `payload` (as
    /// `Project::read_payload` gives it). A payload that does not parse is
    /// [`CommitSignature::Unverified`].
    pub fn verify_payload(&self, payload: &[u8]) -> CommitSignature {
        match shelter_proto::git::commit_signature(payload) {
            Ok(None) => CommitSignature::Unsigned,
            Ok(Some((data, sig))) => self.verify(&data, &sig),
            Err(_) => CommitSignature::Unverified,
        }
    }

    /// Verifies jj's optional `SecureSig` of a commit: `None` is [`CommitSignature::Unsigned`].
    pub fn verify_secure_sig(&self, sig: Option<&jj_lib::backend::SecureSig>) -> CommitSignature {
        match sig {
            None => CommitSignature::Unsigned,
            Some(sig) => self.verify(&sig.data, &sig.sig),
        }
    }
}
