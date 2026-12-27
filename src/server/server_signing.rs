//! The key this server signs commits with, and what is known of each signature.
//!
//! The server writes commits for signed-in users: the first commit of a new project or wiki,
//! edits on the web, and the commits a merge rebases or squashes. It signs them with an ed25519 key of its own, in the
//! form that Git and jj verify ([`crate::server::signing`]). A user's signature proves that the
//! holder of their key signed that exact commit; the server's proves only that this server wrote
//! the commit. [`crate::server::proposals::merge`] has the rule of which rewritten commits are
//! signed.
//!
//! The private key is `commit-signing.key` in the data directory, created on the first start.
//! `server_signing_keys` keeps the public key of every key the server ever used, so replacing
//! the key leaves old signatures valid unless it is revoked. One of them is current, the one that
//! is not retired: [`ServerSigner::ensure_current`] comes before anything is signed.
//!
//! `server_signatures` keeps whose work each commit is ([`Original`]): who signed the commits it
//! replaced, with which key, and for whom the server had written them. [`settle`] has the rule of
//! when the server's signature counts, and every reader of signatures goes through it.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;
use chrono::Utc;
use clap::{Args, Subcommand};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, FromQueryResult, IntoActiveModel as _, QueryFilter as _, QueryOrder as _,
    Set, SqliteTransactionMode, TransactionOptions, TransactionTrait as _,
};
use serde::{Deserialize, Serialize};
use ssh_key::private::Ed25519Keypair;
use ssh_key::{HashAlg, LineEnding, PrivateKey};
use treat::axum::http::header;
use treat::axum::response::{IntoResponse as _, Response};

use crate::AppState;
use crate::server::db;
use crate::server::entities::{server_signature, server_signing_key, signing_key};
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::query::statement;
use crate::server::rest;
use crate::server::signing::{CommitSignature, GIT_NAMESPACE, KeyRing};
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
    /// Loads the key from `dir`, creating it on the first start, and makes it the current one.
    /// Fails for a retired key, which an old copy of the file can bring back, and for one that a
    /// user registered.
    ///
    /// Any other key is retired, so one whose file was lost, or whose replacement was interrupted
    /// ([`rotate`]), is not taken for the current key and can be revoked by itself.
    pub async fn open(dir: &Path, db: &DatabaseConnection) -> anyhow::Result<Self> {
        let path = dir.join(KEY_FILE);
        let signer = Self::from_seed(key_file::load_or_create(&path)?.key);
        let retired = signer.make_current(db, false).await.with_context(|| {
            format!(
                "cannot sign with {}; `shelter-server signing-key rotate` replaces it",
                path.display()
            )
        })?;
        for key in retired {
            tracing::warn!(
                "the commit signing key {key} is not in {} any more. It is retired now, and its \
                 signatures still count. If it leaked, run `shelter-server signing-key revoke \
                 {key}`",
                path.display()
            );
        }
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

    /// Makes this the one key that is not retired, in one transaction: registers it if it is new,
    /// and retires the others, or with `revoke` revokes them too. Gives the fingerprints of those.
    pub(crate) async fn make_current(
        &self,
        db: &DatabaseConnection,
        revoke: bool,
    ) -> anyhow::Result<Vec<String>> {
        let fingerprint = self.fingerprint();
        let now = Utc::now();
        let txn = db
            .begin_with_options(TransactionOptions {
                sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                ..Default::default()
            })
            .await?;
        let registered = signing_key::Entity::find()
            .filter(signing_key::Column::Fingerprint.eq(fingerprint.clone()))
            .one(&txn)
            .await?;
        anyhow::ensure!(
            registered.is_none(),
            "a user registered the key {fingerprint} as their own"
        );
        let mut current = server_signing_key::Entity::find()
            .filter(server_signing_key::Column::RetiredAt.is_null())
            .all(&txn)
            .await?;
        if let Some(own) = current
            .iter()
            .position(|key| key.fingerprint == fingerprint)
        {
            current.swap_remove(own);
        } else {
            anyhow::ensure!(
                !is_server_key(&txn, &fingerprint).await?,
                "the key {fingerprint} is retired"
            );
            server_signing_key::ActiveModel {
                fingerprint: Set(fingerprint),
                public_key: Set(self
                    .key
                    .public_key()
                    .to_openssh()
                    .context("cannot encode the server signing key")?
                    .trim()
                    .to_owned()),
                created_at: Set(now),
                retired_at: Set(None),
                revoked_at: Set(None),
            }
            .insert(&txn)
            .await?;
        }
        let mut replaced = Vec::with_capacity(current.len());
        for key in current {
            replaced.push(key.fingerprint.clone());
            let mut key = key.into_active_model();
            key.retired_at = Set(Some(now));
            if revoke {
                key.revoked_at = Set(Some(now));
            }
            key.update(&txn).await?;
        }
        txn.commit().await?;
        Ok(replaced)
    }

    /// Fails unless this is still the current key: `signing-key rotate` replaces it in the
    /// database and on disk, and a running server keeps the old one. Call before signing, or
    /// before promising to.
    pub async fn ensure_current<C: ConnectionTrait>(&self, db: &C) -> ApiResult<()> {
        let current = server_signing_key::Entity::find_by_id(self.fingerprint())
            .filter(server_signing_key::Column::RetiredAt.is_null())
            .one(db)
            .await?;
        if current.is_none() {
            return Err(ApiError::internal(
                "the commit signing key of this server was replaced; restart the server to load \
                 the new one",
            ));
        }
        Ok(())
    }

    /// The armored signature of the commit `data` (without a `gpgsig` header).
    pub fn sign(&self, data: &[u8]) -> ssh_key::Result<String> {
        self.key
            .sign(GIT_NAMESPACE, HashAlg::Sha512, data)?
            .to_pem(LineEnding::LF)
    }

    /// Signs arbitrary bytes under a custom SSHSIG `namespace` (e.g. release attestations).
    pub fn sign_namespace(&self, namespace: &str, data: &[u8]) -> ssh_key::Result<String> {
        self.key
            .sign(namespace, HashAlg::Sha512, data)?
            .to_pem(LineEnding::LF)
    }

    /// OpenSSH-formatted public key corresponding to this server signer.
    pub fn public_key_openssh(&self) -> ssh_key::Result<String> {
        Ok(self.key.public_key().to_openssh()?.trim().to_owned())
    }
}

/// Verifies an armored SSHSIG signature created by [`ServerSigner::sign_namespace`].
pub fn verify_namespace(
    public_key_openssh: &str,
    namespace: &str,
    data: &[u8],
    signature_pem: &str,
) -> bool {
    let Ok(pubkey) = ssh_key::PublicKey::from_openssh(public_key_openssh) else {
        return false;
    };
    let Ok(sig) = ssh_key::SshSig::from_pem(signature_pem) else {
        return false;
    };
    pubkey.verify(namespace, data, &sig).is_ok()
}

/// Someone whose work a commit is that the server signed. Rewriting the commit again carries
/// them along, however often and by whomever it is merged.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Original {
    pub user_id: UserId,
    /// The fingerprint of the key that they signed the replaced commit with. `None` when the
    /// server wrote that commit for them.
    pub key: Option<String>,
    /// Known only from the record of another project, which not everyone may read, so views don't
    /// name them.
    #[serde(default)]
    pub elsewhere: bool,
}

/// `originals` sorted, each once.
pub fn distinct(mut originals: Vec<Original>) -> Vec<Original> {
    originals.sort_unstable();
    // Those of this project sort before the same ones from elsewhere.
    originals.dedup_by(|next, first| next.user_id == first.user_id && next.key == first.key);
    originals
}

/// A commit this server signed, as [`record`] stores it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    /// Lower-case hex.
    pub commit_id: String,
    /// Empty for a commit that replaces none: it is the work of the user it is signed for.
    pub originals: Vec<Original>,
}

/// Records that the server signed `commits` of the project `project_id` for `user`. Call before
/// publishing them. This is the only writer of records: a push can bring a commit that the server
/// signed to another project, but not add or change what is recorded of it.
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
        original_signers: Set(serde_json::json!(signed.originals)),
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
    /// Who had signed the commits this one replaced, to follow "signed by": usernames, and
    /// `Shelter for {username}` for those that this server had written. Sorted.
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

/// The records of a commit whose signature by this server counts ([`settle`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerSigned {
    /// Whose work the commit is, from every record of it.
    pub originals: Vec<Original>,
    /// What the views of the project say, from its own record alone.
    pub names: ServerSignature,
}

#[derive(FromQueryResult)]
struct Person {
    id: UserId,
    username: String,
    banned: bool,
}

/// Decides which of `signatures`, each with the ID (hex) of its commit, count among those the
/// server made ([`CommitSignature::ServerKey`]). It is the one place with this rule, for the
/// gates, merges, pushes, and views of the project `project_id`:
///
/// - The commit has a record, in any project, since a commit can be pushed to others. Without
///   one, nobody knows whose work it is. Records go away with their project.
/// - Everyone whose work it is still counts, in every record of it: those who signed a commit it
///   replaced have that key registered and are not banned (as `keys` has it), and those the
///   server wrote it for exist and are not banned.
///
/// One that counts becomes [`CommitSignature::Server`], any other [`CommitSignature::Unverified`].
/// The records of all `signatures` are read in one query, and the users they name in another.
pub async fn settle<'a, C: ConnectionTrait>(
    db: &C,
    keys: &KeyRing,
    project_id: &ProjectId,
    signatures: impl IntoIterator<Item = (String, &'a mut CommitSignature)>,
) -> Result<(), DbErr> {
    let pending: Vec<(String, &mut CommitSignature)> = signatures
        .into_iter()
        .filter(|(_, signature)| matches!(signature, CommitSignature::ServerKey))
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let commit_ids: Vec<&str> = pending.iter().map(|(id, _)| id.as_str()).collect();
    // One JSON parameter: a push can land more commits than SQLite takes parameters.
    let rows = server_signature::Entity::find()
        .filter(Expr::cust_with_values(
            "commit_id IN (SELECT value FROM json_each(?))",
            [serde_json::json!(commit_ids).to_string()],
        ))
        .all(db)
        .await?;
    let mut records: HashMap<String, Vec<(server_signature::Model, Option<Vec<Original>>)>> =
        HashMap::new();
    let mut user_ids: Vec<UserId> = Vec::new();
    for row in rows {
        let originals = originals_of(&row);
        user_ids.extend(row.user_id.clone());
        user_ids.extend(originals.iter().flatten().map(|by| by.user_id.clone()));
        records
            .entry(row.commit_id.clone())
            .or_default()
            .push((row, originals));
    }
    user_ids.sort_unstable();
    user_ids.dedup();
    let people: HashMap<UserId, Person> = if user_ids.is_empty() {
        HashMap::new()
    } else {
        Person::find_by_statement(statement(
            "SELECT u.id, u.username, EXISTS (
                 SELECT 1 FROM treat_auth_accounts a WHERE a.user_id = u.id AND a.banned
             ) AS banned
             FROM users u WHERE u.id IN (SELECT value FROM json_each(?))",
            [serde_json::json!(user_ids).to_string().into()],
        ))
        .all(db)
        .await?
        .into_iter()
        .map(|person| (person.id.clone(), person))
        .collect()
    };
    let counts = |by: &Original| match &by.key {
        Some(key) => keys.accepts(key, &by.user_id),
        None => people.get(&by.user_id).is_some_and(|person| !person.banned),
    };
    let name = |id: &UserId| people.get(id).map(|person| person.username.clone());

    for (commit_id, signature) in pending {
        let mut all = Vec::new();
        let mut names = ServerSignature::default();
        let mut valid = false;
        for (row, originals) in records.get(&commit_id).into_iter().flatten() {
            valid = originals
                .as_ref()
                .is_some_and(|originals| originals.iter().all(counts));
            if !valid {
                break;
            }
            let here = row.project_id == *project_id;
            if here {
                names = names_of(row, originals.iter().flatten(), &name);
            }
            all.extend(originals.iter().flatten().cloned().map(|by| Original {
                elsewhere: by.elsewhere || !here,
                ..by
            }));
        }
        *signature = if valid {
            CommitSignature::Server(ServerSigned {
                originals: distinct(all),
                names,
            })
        } else {
            CommitSignature::Unverified
        };
    }
    Ok(())
}

/// Whose work the commit of `row` is. `None` when the row doesn't say: its user was deleted, or
/// it is of the first version, which kept usernames.
fn originals_of(row: &server_signature::Model) -> Option<Vec<Original>> {
    let originals: Vec<Original> = serde_json::from_value(row.original_signers.clone()).ok()?;
    if !originals.is_empty() {
        return Some(originals);
    }
    Some(vec![Original {
        user_id: row.user_id.clone()?,
        key: None,
        elsewhere: false,
    }])
}

/// What the views of the project of `row` say of its commit, the work of `originals`.
fn names_of<'a>(
    row: &server_signature::Model,
    originals: impl Iterator<Item = &'a Original>,
    name: &impl Fn(&UserId) -> Option<String>,
) -> ServerSignature {
    let mut original_signers: Vec<String> = originals
        // "Signed by Shelter for carol" says it already.
        .filter(|by| {
            !by.elsewhere && (by.key.is_some() || Some(&by.user_id) != row.user_id.as_ref())
        })
        .filter_map(|by| {
            let name = name(&by.user_id)?;
            Some(match by.key {
                Some(_) => name,
                None => format!("Shelter for {name}"),
            })
        })
        .collect();
    original_signers.sort_unstable();
    original_signers.dedup();
    ServerSignature {
        user: row.user_id.as_ref().and_then(name),
        original_signers,
    }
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

/// Runs the `signing-key` subcommand on the data directory `dir`.
pub async fn run(storage: Arc<Storage>, dir: &Path, args: SigningKeyArgs) -> anyhow::Result<()> {
    let db = db::connect_sqlite(storage.pool().clone());
    db::sync_schema(&db).await?;
    println!("Data directory: {}", std::path::absolute(dir)?.display());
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
            let rotated = rotate(dir, &db, revoke).await?;
            for key in rotated.replaced {
                println!("{} {key}", if revoke { "Revoked" } else { "Retired" });
            }
            println!(
                "Commits are now signed with {}",
                rotated.signer.fingerprint()
            );
        }
        SigningKeyCommand::Revoke { fingerprint } => {
            revoke_key(&db, &fingerprint).await?;
            println!("Revoked {fingerprint}");
        }
    }
    Ok(())
}

/// What [`rotate`] did.
pub(crate) struct Rotated {
    pub signer: ServerSigner,
    /// The keys it retired, or revoked.
    pub replaced: Vec<String>,
}

/// Replaces the key file in `dir` with a new key, and retires the current key, or with `revoke`
/// revokes it, which fails when there is none.
///
/// The file is replaced first. When the rows fail, nothing else has changed, and running it again
/// finishes the job. A server started before that retires the old key ([`ServerSigner::open`]),
/// and [`revoke_key`] is then what revokes it.
pub(crate) async fn rotate(
    dir: &Path,
    db: &DatabaseConnection,
    revoke: bool,
) -> anyhow::Result<Rotated> {
    if revoke {
        let current = server_signing_key::Entity::find()
            .filter(server_signing_key::Column::RetiredAt.is_null())
            .one(db)
            .await?;
        anyhow::ensure!(
            current.is_some(),
            "there is no current key to revoke in {}",
            dir.display()
        );
    }
    let next = dir.join(format!("{KEY_FILE}.new"));
    // A leftover of an interrupted run may have leaked like the key it was to replace.
    match std::fs::remove_file(&next) {
        Err(err) if err.kind() != ErrorKind::NotFound => {
            return Err(err).with_context(|| format!("failed to remove {}", next.display()));
        }
        _ => {}
    }
    let file = key_file::load_or_create(&next)?;
    anyhow::ensure!(
        file.created,
        "{} appeared meanwhile; is another rotate running?",
        next.display()
    );
    let signer = ServerSigner::from_seed(file.key);
    let path = dir.join(KEY_FILE);
    std::fs::rename(&next, &path)
        .with_context(|| format!("failed to replace {}", path.display()))?;
    let replaced = signer.make_current(db, revoke).await.with_context(|| {
        format!(
            "{} holds a new key, but the old one still counts; run this command again before you \
             start the server",
            path.display()
        )
    })?;
    Ok(Rotated { signer, replaced })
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
