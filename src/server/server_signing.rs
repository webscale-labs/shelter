//! The key this server signs commits with, and what is known of each signature.
//!
//! The server writes commits for signed-in users: the first commit of a new project, and the
//! commits a merge rebases or squashes. It signs them with an ed25519 key of its own, in the form
//! that Git and jj verify ([`crate::server::signing`]). A user's signature proves that the
//! holder of their key signed that exact commit; the server's proves only that this server wrote
//! the commit. [`crate::server::proposals::merge`] has the rule of which rewritten commits are
//! signed.
//!
//! The private key is `commit-signing.key` in the data directory, created on the first start.
//! `server_signing_keys` keeps the public key of every key the server ever used, so replacing
//! the key leaves old signatures valid unless it is revoked. `server_signatures` keeps for whom
//! a commit was signed and who had signed the commits it replaced.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;
use chrono::Utc;
use clap::{Args, Subcommand};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _, QueryOrder as _, Set,
};
use ssh_key::private::Ed25519Keypair;
use ssh_key::{HashAlg, LineEnding, PrivateKey};
use treat::axum::http::header;
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::db;
use crate::server::entities::{server_signature, server_signing_key, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::rest;
use crate::server::signing::GIT_NAMESPACE;
use crate::server::storage::Storage;
use crate::server::typeid::{ProjectId, UserId};

const KEY_FILE: &str = "commit-signing.key";

/// The principal of the server's keys in an `allowed_signers` file.
const PRINCIPAL: &str = "shelter";

/// The current signing key of the server.
pub struct ServerSigner {
    key: PrivateKey,
}

impl ServerSigner {
    /// Loads the key from `dir`, creating it on the first start, and registers its public key.
    /// Fails for a retired key, which an old copy of the file can bring back.
    pub async fn open(dir: &Path, db: &DatabaseConnection) -> anyhow::Result<Self> {
        let path = dir.join(KEY_FILE);
        let file = key_file::load_or_create(&path)?;
        let signer = Self::from_seed(file.key);
        let row = signer.register(db).await?;
        anyhow::ensure!(
            row.retired_at.is_none(),
            "{} holds the retired key {}; run `shelter-server signing-key rotate`",
            path.display(),
            row.fingerprint
        );
        Ok(signer)
    }

    pub(crate) fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: PrivateKey::from(Ed25519Keypair::from_seed(&seed)),
        }
    }

    pub fn fingerprint(&self) -> String {
        self.key.fingerprint(HashAlg::Sha256).to_string()
    }

    /// The row of this key, inserted unless it exists.
    pub(crate) async fn register(
        &self,
        db: &DatabaseConnection,
    ) -> anyhow::Result<server_signing_key::Model> {
        let fingerprint = self.fingerprint();
        if let Some(row) = server_signing_key::Entity::find_by_id(fingerprint.clone())
            .one(db)
            .await?
        {
            return Ok(row);
        }
        let row = server_signing_key::ActiveModel {
            fingerprint: Set(fingerprint),
            public_key: Set(self
                .key
                .public_key()
                .to_openssh()
                .context("cannot encode the server signing key")?
                .trim()
                .to_owned()),
            created_at: Set(Utc::now()),
            retired_at: Set(None),
            revoked_at: Set(None),
        };
        Ok(row.insert(db).await?)
    }

    /// The armored signature of the commit `data` (without a `gpgsig` header).
    pub fn sign(&self, data: &[u8]) -> ssh_key::Result<String> {
        self.key
            .sign(GIT_NAMESPACE, HashAlg::Sha512, data)?
            .to_pem(LineEnding::LF)
    }
}

/// A commit this server signed, as [`record`] stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    /// Lower-case hex.
    pub commit_id: String,
    pub original_signers: Vec<String>,
}

/// Records that the server signed `commits` of the project `project_id` for `user`. Call before
/// publishing them.
pub async fn record<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    user: &UserId,
    commits: &[Signed],
) -> ApiResult<()> {
    if commits.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    let rows = commits.iter().map(|signed| server_signature::ActiveModel {
        project_id: Set(project_id.clone()),
        commit_id: Set(signed.commit_id.clone()),
        user_id: Set(Some(user.clone())),
        original_signers: Set(signed.original_signers.clone().into()),
        created_at: Set(now),
    });
    server_signature::Entity::insert_many(rows)
        .on_conflict_do_nothing()
        .exec(db)
        .await?;
    Ok(())
}

/// For whom the server signed a commit.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerSignature {
    /// The username of who the commit was signed for; `None` when that isn't known here, such as
    /// for a commit pushed from another project.
    pub user: Option<String>,
    /// Usernames of who had signed the commits this one replaced, sorted.
    pub original_signers: Vec<String>,
}

impl ServerSignature {
    /// Who signed, to follow "signed by". It has a space, so it is never a username.
    pub fn label(&self) -> String {
        match &self.user {
            Some(user) => format!("Shelter for {user}"),
            None => "this Shelter server".to_owned(),
        }
    }
}

/// What is known of the server's signatures on `commit_ids` (hex) of the project `project_id`; a
/// commit without a record is left out.
pub async fn signatures<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    commit_ids: Vec<String>,
) -> Result<HashMap<String, ServerSignature>, DbErr> {
    if commit_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = server_signature::Entity::find()
        .filter(server_signature::Column::ProjectId.eq(project_id.clone()))
        .filter(server_signature::Column::CommitId.is_in(commit_ids))
        .find_also_related(user::Entity)
        .all(db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(row, user)| {
            let signature = ServerSignature {
                user: user.map(|user| user.username),
                original_signers: serde_json::from_value(row.original_signers).unwrap_or_default(),
            };
            (row.commit_id, signature)
        })
        .collect())
}

/// Whether the server signs, or once signed, with the key `fingerprint`.
pub async fn is_server_key<C: ConnectionTrait>(db: &C, fingerprint: &str) -> Result<bool, DbErr> {
    Ok(
        server_signing_key::Entity::find_by_id(fingerprint.to_owned())
            .one(db)
            .await?
            .is_some(),
    )
}

/// `GET /api/v1/server-signing-keys`: the server's keys that are not revoked, as an
/// `allowed_signers` file for `git verify-commit` and jj.
pub async fn rest_allowed_signers(state: &AppState) -> Response {
    match allowed_signers(&state.db).await {
        Ok(text) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response(),
        Err(err) => rest::error_response(ApiError::from(err)),
    }
}

pub(crate) async fn allowed_signers<C: ConnectionTrait>(db: &C) -> Result<String, DbErr> {
    let keys = server_signing_key::Entity::find()
        .filter(server_signing_key::Column::RevokedAt.is_null())
        .order_by_asc(server_signing_key::Column::CreatedAt)
        .all(db)
        .await?;
    Ok(keys
        .iter()
        .map(|key| {
            format!(
                "{PRINCIPAL} namespaces=\"{GIT_NAMESPACE}\" {}\n",
                key.public_key
            )
        })
        .collect())
}

/// Manages the key that this server signs commits with. Stop the server first: it reads the key
/// when it starts.
#[derive(Args, Debug)]
pub struct SigningKeyArgs {
    #[command(subcommand)]
    pub command: SigningKeyCommand,
}

#[derive(Subcommand, Debug)]
pub enum SigningKeyCommand {
    /// Lists the current key and the ones it replaced.
    List,
    /// Replaces the key. Signatures of the old one stay valid, unless `--revoke` is given.
    Rotate {
        /// Revokes the old key too, for example after a leak: commits it signed no longer count
        /// as signed.
        #[arg(long)]
        revoke: bool,
    },
    /// Revokes a retired key: commits it signed no longer count as signed.
    Revoke {
        /// `SHA256:…`, as `list` prints it.
        fingerprint: String,
    },
}

/// Runs the `signing-key` subcommand.
pub async fn run(storage: Arc<Storage>, dir: &Path, args: SigningKeyArgs) -> anyhow::Result<()> {
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    match args.command {
        SigningKeyCommand::List => {
            let keys = server_signing_key::Entity::find()
                .order_by_asc(server_signing_key::Column::CreatedAt)
                .all(&db)
                .await?;
            for key in keys {
                let state = match (key.revoked_at, key.retired_at) {
                    (Some(at), _) => format!("revoked {}", at.format("%Y-%m-%d")),
                    (None, Some(at)) => format!("retired {}", at.format("%Y-%m-%d")),
                    (None, None) => "current".to_owned(),
                };
                println!("{}\t{state}\t{}", key.fingerprint, key.public_key);
            }
        }
        SigningKeyCommand::Rotate { revoke } => {
            let new = rotate(dir, &db, revoke).await?;
            println!("Commits are now signed with {}", new.fingerprint());
        }
        SigningKeyCommand::Revoke { fingerprint } => {
            revoke_key(&db, &fingerprint).await?;
            println!("Revoked {fingerprint}");
        }
    }
    Ok(())
}

/// Replaces the key file in `dir` with a new key, and retires every other key. The file is
/// replaced first: when the rows fail, running it again finishes the job.
pub(crate) async fn rotate(
    dir: &Path,
    db: &DatabaseConnection,
    revoke: bool,
) -> anyhow::Result<ServerSigner> {
    let path = dir.join(KEY_FILE);
    let next: PathBuf = dir.join(format!("{KEY_FILE}.new"));
    let signer = ServerSigner::from_seed(key_file::load_or_create(&next)?.key);
    std::fs::rename(&next, &path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    signer.register(db).await?;
    let now = Utc::now();
    let replaced = server_signing_key::Entity::find()
        .filter(server_signing_key::Column::Fingerprint.ne(signer.fingerprint()))
        .filter(server_signing_key::Column::RetiredAt.is_null())
        .all(db)
        .await?;
    for key in replaced {
        let mut key = key.into_active_model();
        key.retired_at = Set(Some(now));
        if revoke {
            key.revoked_at = Set(Some(now));
        }
        key.update(db).await?;
    }
    Ok(signer)
}

/// Revokes the retired key `fingerprint`.
pub(crate) async fn revoke_key(db: &DatabaseConnection, fingerprint: &str) -> anyhow::Result<()> {
    let key = server_signing_key::Entity::find_by_id(fingerprint.to_owned())
        .one(db)
        .await?
        .with_context(|| format!("this server has no signing key {fingerprint}"))?;
    anyhow::ensure!(
        key.retired_at.is_some(),
        "{fingerprint} is the current key; replace it with `signing-key rotate --revoke`"
    );
    if key.revoked_at.is_none() {
        let mut key = key.into_active_model();
        key.revoked_at = Set(Some(Utc::now()));
        key.update(db).await?;
    }
    Ok(())
}
