//! Verification of commit signatures against the SSH keys users register
//! ([`signing_keys`](crate::server::signing_keys)).
//!
//! Only SSH signatures verify: jj's `ssh` signing backend and `git -c gpg.format=ssh` put an
//! armored sshsig (`-----BEGIN SSH SIGNATURE-----`, namespace `git`) in the commit's `gpgsig`
//! header, over the commit object without that header. A signature is
//! [`CommitSignature::Verified`] when it is cryptographically valid for the commit and the key
//! inside it is registered to a user who is not banned; that user is the signer. The committer's
//! name and email play no part. OpenPGP and X.509 signatures, malformed ones, other namespaces,
//! and keys nobody (active) registered are [`CommitSignature::Unverified`].
//!
//! A [`KeyRing`] is a snapshot of the registered keys, loaded once per request
//! ([`KeyRing::load`]) and then used for any number of commits. Bans live in treat-auth's
//! `treat_auth_accounts.banned` (not on `users`): the keys of a banned user are left out, so a
//! ban turns that user's signatures unverified until an unban.

use std::collections::HashMap;

use sea_orm::{ConnectionTrait, DbErr, FromQueryResult, Statement};
use ssh_key::{HashAlg, PublicKey, SshSig};

use crate::server::typeid::{SigningKeyId, UserId};

/// The sshsig namespace of Git (and jj) commit signatures.
pub const GIT_NAMESPACE: &str = "git";

/// The armor that starts an SSH signature.
const SSH_ARMOR: &str = "-----BEGIN SSH SIGNATURE-----";

/// What the signature of a commit proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitSignature {
    /// The commit has no signature.
    Unsigned,
    /// The commit has a signature that does not verify: not SSH, malformed, of another
    /// namespace, not over this commit, or made by a key no active user registered.
    Unverified,
    /// A valid signature by the registered key `key_id` of the user `user_id` (`username`).
    Verified {
        key_id: SigningKeyId,
        user_id: UserId,
        username: String,
    },
}

impl CommitSignature {
    pub fn is_verified(&self) -> bool {
        matches!(self, Self::Verified { .. })
    }

    /// The username of the signer of a verified signature.
    pub fn signer(&self) -> Option<&str> {
        match self {
            Self::Verified { username, .. } => Some(username),
            Self::Unsigned | Self::Unverified => None,
        }
    }
}

/// A registered key's owner.
#[derive(Clone, Debug)]
struct Signer {
    key_id: SigningKeyId,
    user_id: UserId,
    username: String,
}

/// The signing keys of active (not banned) users, by SHA-256 fingerprint (`SHA256:...`).
#[derive(Clone, Debug, Default)]
pub struct KeyRing {
    keys: HashMap<String, Signer>,
}

#[derive(FromQueryResult)]
struct KeyRow {
    id: SigningKeyId,
    user_id: UserId,
    username: String,
    fingerprint: String,
}

impl KeyRing {
    /// The registered keys of every user without a ban.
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
                    row.fingerprint,
                    Signer {
                        key_id: row.id,
                        user_id: row.user_id,
                        username: row.username,
                    },
                )
            })
            .collect();
        Ok(KeyRing { keys })
    }

    /// Verifies the signature `sig` (the `gpgsig` header's value) over `data` (the commit
    /// without that header), as [`shelter_proto::git::commit_signature`] splits a commit and
    /// jj's `SecureSig` holds them.
    pub fn verify(&self, data: &[u8], sig: &[u8]) -> CommitSignature {
        let Ok(text) = std::str::from_utf8(sig) else {
            return CommitSignature::Unverified;
        };
        let text = text.trim();
        if !text.starts_with(SSH_ARMOR) {
            return CommitSignature::Unverified;
        }
        let Ok(signature) = SshSig::from_pem(text) else {
            return CommitSignature::Unverified;
        };
        if signature.namespace() != GIT_NAMESPACE {
            return CommitSignature::Unverified;
        }
        let key = signature.public_key();
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
        // Unknown keys need no cryptography.
        let Some(signer) = self.keys.get(&fingerprint) else {
            return CommitSignature::Unverified;
        };
        let public = PublicKey::new(key.clone(), "");
        if public.verify(GIT_NAMESPACE, data, &signature).is_err() {
            return CommitSignature::Unverified;
        }
        CommitSignature::Verified {
            key_id: signer.key_id.clone(),
            user_id: signer.user_id.clone(),
            username: signer.username.clone(),
        }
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

    /// Whether no active user registered a key.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}
