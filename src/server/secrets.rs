//! Per-project write-only secrets encrypted at rest with `secrets.key` (AES-256-GCM with
//! `project_id` as associated data) and secret-use audit logging (`agent-docs/nix-forge-plan.md` §1).
//!
//! Those of a project's apps are in a table of their own: see [`app_access`](crate::server::app_access).

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context as _, ensure};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, IntoActiveModel as _, PaginatorTrait as _, QueryFilter as _, QueryOrder as _,
    QuerySelect as _, Set,
};
use sha2::Digest as _;
use shelter_proto::host_pattern::{canonical_host_pattern, split_pattern};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::app_access;
use crate::server::app_backups;
use crate::server::auth::SignedIn;
use crate::server::ci::guest;
use crate::server::ci_options;
use crate::server::data_lock;
use crate::server::database_backups;
use crate::server::db::{self, write_txn};
use crate::server::entities::{
    project_app_backup, project_app_secret, project_secret, project_ssh_ca_key, secret_audit_event,
    user,
};
use crate::server::enums::{AppEnvironment, ProjectSecretKind, SecretAvailability};
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::query::{exists, scalar, statement};
use crate::server::storage::Storage;
use crate::server::typeid::{
    ProjectAppBackupId, ProjectId, ProjectSecretId, SecretAuditId, UserId,
};

pub(crate) const KEY_FILE: &str = "secrets.key";
/// What the value in `shelter_secrets_key` is encrypted for.
const NOTED: &str = "the key of this database";
/// Envelope format byte for AES-256-GCM (1-byte version + 12-byte nonce + ciphertext+tag).
const ENVELOPE_V1: u8 = 0x01;
const NONCE_LEN: usize = 12;
/// How much longer an envelope is than what is in it.
pub(crate) const ENVELOPE_OVERHEAD: usize = 1 + NONCE_LEN + 16;
const MAX_SECRET_VALUE_BYTES: usize = 64 << 10;
pub(crate) const MAX_ALLOWED_HOSTS: usize = 32;
const MAX_SECRETS_PER_PROJECT: u64 = 128;

const FORBIDDEN_HEADERS: &[&str] = &[
    "connection",
    "proxy-connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "host",
    "content-length",
];

/// Server-wide master key used to encrypt per-project secrets and per-project SSH CA keys.
pub struct SecretVault {
    key: [u8; 32],
}

impl fmt::Debug for SecretVault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretVault(<redacted>)")
    }
}

impl SecretVault {
    /// The vault with the key in `data_dir`, which has to be the one of `db`. Only a new server makes a key: any other
    /// one would hide that the old one is lost, and with it all secrets and backups.
    pub async fn open(data_dir: &Path, db: &DatabaseConnection) -> anyhow::Result<Self> {
        let path = data_dir.join(KEY_FILE);
        let noted = noted(db).await?;
        let remedy = "Restore the file from your copy. If it is lost for good, see \"Project secrets key\" \
                      in docs/operations.md";
        if !path.try_exists()? {
            let is_new = "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM users)
                              AND NOT EXISTS (SELECT 1 FROM shelter_projects)";
            ensure!(
                noted.is_none() && exists(db, is_new, []).await?,
                "{} is missing. Without it, nobody can read the secrets of projects and the backups. {remedy}",
                path.display()
            );
        }
        let file = key_file::load_or_create(&path)?;
        if file.created {
            tracing::warn!(
                path = %path.display(),
                "made the key that encrypts secrets and backups; keep a copy of it in another place"
            );
        }
        let vault = Self { key: file.key };
        ensure!(
            vault.is_of(db).await?,
            "{} is another key than the one of this database. {remedy}",
            path.display()
        );
        if noted.is_none() {
            vault.note(db).await?;
        }
        Ok(vault)
    }

    /// Whether this is the key of `db`.
    async fn is_of(&self, db: &DatabaseConnection) -> anyhow::Result<bool> {
        match noted(db).await? {
            Some(noted) => Ok(self.decrypt(NOTED, &noted).is_ok()),
            // No version that notes the key was started yet.
            None => self.opens_a_row(db).await,
        }
    }

    /// The vault with the key in `data_dir`, if it is there. Whether it is the right one, only what it opens can say.
    pub(crate) fn load(data_dir: &Path) -> anyhow::Result<Option<Self>> {
        let path = data_dir.join(KEY_FILE);
        if !path.try_exists()? {
            return Ok(None);
        }
        let key = key_file::load_or_create(&path)?.key;
        Ok(Some(Self { key }))
    }

    /// Writes down which key the database has, as a value that only this one opens.
    async fn note(&self, db: &impl ConnectionTrait) -> anyhow::Result<()> {
        let note =
            "INSERT INTO shelter_secrets_key (one, sealed) VALUES (1, ?) ON CONFLICT DO NOTHING";
        let sealed = self.encrypt(NOTED, b"")?;
        db.execute_raw(statement(note, [sealed.into()])).await?;
        Ok(())
    }

    /// Whether this key decrypts anything in `db`, or there is nothing.
    async fn opens_a_row(&self, db: &DatabaseConnection) -> anyhow::Result<bool> {
        let secrets = project_secret::Entity::find()
            .select_only()
            .columns([
                project_secret::Column::ProjectId,
                project_secret::Column::Ciphertext,
            ])
            .into_tuple::<(ProjectId, Vec<u8>)>()
            .all(db)
            .await?;
        let app_secrets = project_app_secret::Entity::find()
            .select_only()
            .columns([
                project_app_secret::Column::ProjectId,
                project_app_secret::Column::Environment,
                project_app_secret::Column::Name,
                project_app_secret::Column::Ciphertext,
            ])
            .into_tuple::<(ProjectId, AppEnvironment, String, Vec<u8>)>()
            .all(db)
            .await?;
        let ca_keys = project_ssh_ca_key::Entity::find()
            .select_only()
            .columns([
                project_ssh_ca_key::Column::ProjectId,
                project_ssh_ca_key::Column::Ciphertext,
            ])
            .into_tuple::<(ProjectId, Vec<u8>)>()
            .all(db)
            .await?;
        let backups = project_app_backup::Entity::find()
            .select_only()
            .columns([
                project_app_backup::Column::ProjectId,
                project_app_backup::Column::Id,
                project_app_backup::Column::Key,
            ])
            .into_tuple::<(ProjectId, ProjectAppBackupId, Vec<u8>)>()
            .all(db)
            .await?;
        let opens = |owner: &str, row: &[u8]| self.decrypt(owner, row).is_ok();
        let is_empty = secrets.is_empty()
            && app_secrets.is_empty()
            && ca_keys.is_empty()
            && backups.is_empty();
        Ok(is_empty
            || (secrets.iter().chain(&ca_keys)).any(|(project, row)| opens(project.as_str(), row))
            || app_secrets.iter().any(|(project, environment, name, row)| {
                opens(&app_access::bound_to(project, *environment, name), row)
            })
            || (backups.iter())
                .any(|(project, id, key)| opens(&app_backups::bound_to(project, id), key)))
    }

    #[cfg(test)]
    pub(crate) fn from_seed(key: [u8; 32]) -> Self {
        Self { key }
    }

    /// The start of the SHA-256 of `secrets.key`, as `sha256sum` prints it. It says which key something needs, and
    /// nothing else about the key.
    pub(crate) fn fingerprint(&self) -> String {
        let file = format!("{}\n", hex::encode(self.key));
        hex::encode(&sha2::Sha256::digest(file)[..8])
    }

    /// Encrypts `plaintext` bound to `owner` as AAD: the ID of a project, or more for a table of its own.
    pub fn encrypt(&self, owner: &str, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).context("generate random AEAD nonce")?;
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32-byte key");
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: owner.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("secret encryption failed"))?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        out.push(ENVELOPE_V1);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts `envelope`, which has to be bound to `owner`.
    pub fn decrypt(&self, owner: &str, envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
        ensure!(
            envelope.len() > 1 + NONCE_LEN,
            "encrypted secret envelope is truncated"
        );
        ensure!(
            envelope[0] == ENVELOPE_V1,
            "unsupported encrypted secret envelope version {}",
            envelope[0]
        );
        let nonce = Nonce::from_slice(&envelope[1..1 + NONCE_LEN]);
        let ciphertext = &envelope[1 + NONCE_LEN..];
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32-byte key");
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: ciphertext,
                    aad: owner.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("secret authentication failed"))
    }
}

/// The value that only the key of `db` opens, once a server wrote it down.
async fn noted(db: &DatabaseConnection) -> anyhow::Result<Option<Vec<u8>>> {
    Ok(scalar(db, "SELECT sealed FROM shelter_secrets_key", []).await?)
}

/// Why the `secrets.key` in `data_dir` can't open what `db` has. Fails if it can, and also if the file can't be read: that
/// says nothing about the key in it.
async fn why_lost(db: &DatabaseConnection, data_dir: &Path) -> anyhow::Result<String> {
    let path = data_dir.join(KEY_FILE);
    let path = path.display();
    match std::fs::read(data_dir.join(KEY_FILE)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(format!("{path} is missing."));
        }
        read => read.with_context(|| format!("failed to read {path}"))?,
    };
    let vault = match SecretVault::load(data_dir) {
        Ok(vault) => vault.with_context(|| format!("{path} went away"))?,
        Err(error) => return Ok(format!("{path} has no key: {error:#}.")),
    };
    ensure!(
        !vault.is_of(db).await?,
        "{path} is the key of this database, so nothing is lost"
    );
    Ok(format!(
        "{path} is another key than the one of this database."
    ))
}

/// How much only a lost `secrets.key` can open.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Lost {
    /// Of projects.
    pub secrets: i64,
    pub app_secrets: i64,
    pub ca_keys: i64,
    pub app_backups: i64,
    pub database_backups: i64,
}

/// The way out if `secrets.key` is lost: with `apply`, deletes what only it opens, and makes a new one. Gives how much
/// that is.
pub(crate) async fn reset(
    storage: &Storage,
    db: &DatabaseConnection,
    data_dir: &Path,
    apply: bool,
) -> anyhow::Result<Lost> {
    why_lost(db, data_dir).await?;
    let path = data_dir.join(KEY_FILE);
    let is_there = path.try_exists()?;
    let count = async |table: &str| -> anyhow::Result<i64> {
        let count = scalar(db, format!("SELECT count(*) FROM {table}"), []).await?;
        Ok(count.unwrap_or_default())
    };
    let lost = Lost {
        secrets: count("project_secrets").await?,
        app_secrets: count("project_app_secrets").await?,
        ca_keys: count("project_ssh_ca_keys").await?,
        app_backups: count("project_app_backups").await?,
        // This database can be older than those in the store.
        database_backups: i64::try_from(database_backups::count(storage).await?)?,
    };
    if !apply {
        return Ok(lost);
    }
    let old = data_dir.join(format!("{KEY_FILE}.old"));
    ensure!(
        !is_there || !old.try_exists()?,
        "move {} elsewhere first: the wrong key goes there",
        old.display()
    );
    database_backups::delete_all(storage).await?;
    let txn = write_txn(db).await?;
    for table in [
        "project_secrets",
        "project_app_secrets",
        "project_ssh_ca_keys",
        "project_app_backups",
        "shelter_secrets_key",
    ] {
        txn.execute_unprepared(&format!("DELETE FROM {table}"))
            .await?;
    }
    txn.commit().await?;
    if is_there {
        std::fs::rename(&path, old)?;
    }
    let vault = SecretVault {
        key: key_file::load_or_create(&path)?.key,
    };
    vault.note(db).await?;
    Ok(lost)
}

/// Makes a new `secrets.key` after the old one is lost for good. Deletes what only the old one opens: the secrets of
/// projects and apps, the SSH CA keys, and all backups. The server must not run.
#[derive(clap::Args, Debug)]
pub struct ResetSecretsArgs {
    /// Does it. Without this, the command only says what would go.
    #[arg(long)]
    apply: bool,
}

pub async fn run_reset(
    storage: Arc<Storage>,
    data_dir: &Path,
    args: ResetSecretsArgs,
) -> anyhow::Result<()> {
    let _lock = data_lock::take(data_dir)?;
    let db = db::for_command(&storage).await?;
    println!("{}", why_lost(&db, data_dir).await?);
    let lost = reset(&storage, &db, data_dir, args.apply).await?;
    let went = if args.apply {
        "Deleted"
    } else {
        "This would delete"
    };
    println!(
        "{went} {} secrets of projects, {} secrets of apps, {} SSH CA keys, {} backups of the data of apps, and {} \
         backups of the database.",
        lost.secrets, lost.app_secrets, lost.ca_keys, lost.app_backups, lost.database_backups
    );
    match args.apply {
        true => println!(
            "{} is new. Keep a copy of it in another place.",
            data_dir.join(KEY_FILE).display()
        ),
        false => println!("Run it again with --apply to do so, and to make a new secrets.key."),
    }
    Ok(())
}

pub(crate) fn decrypt_text(
    vault: &SecretVault,
    owner: &str,
    envelope: &[u8],
) -> anyhow::Result<String> {
    String::from_utf8(vault.decrypt(owner, envelope)?).context("decrypted secret is not UTF-8")
}

/// Write-only metadata summary of a stored project secret (never includes secret bytes).
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSecretSummary {
    pub id: String,
    pub name: String,
    pub kind: ProjectSecretKind,
    pub header_name: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub availability: SecretAvailability,
    pub has_dry_run_value: bool,
    /// True when this secret's value enters the VM (currently only `file` kind).
    pub enters_vm: bool,
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
}

/// Request payload to create or replace a project secret.
#[treat::schema]
#[derive(Clone)]
pub struct UpsertProjectSecret {
    pub name: String,
    pub kind: ProjectSecretKind,
    /// Optional HTTP header name for `http_header` secrets (empty/None = any allowed header).
    pub header_name: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub availability: Option<SecretAvailability>,
    #[form(sensitive)]
    pub value: String,
    pub dry_run_value: Option<String>,
}

impl fmt::Debug for UpsertProjectSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpsertProjectSecret")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("header_name", &self.header_name)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("availability", &self.availability)
            .field("value", &"<redacted>")
            .field("has_dry_run_value", &self.dry_run_value.is_some())
            .finish()
    }
}

/// Audit log entry: a job used a secret, an app got it, or someone changed it.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretAuditSummary {
    pub id: String,
    pub name: String,
    pub job_id: Option<i64>,
    pub host: String,
    pub port: i32,
    pub action: String,
    pub hit_count: i64,
    pub created_at: DateTime<Utc>,
    /// The username of who changed the secret.
    pub actor: Option<String>,
    /// Of the app that got the secret, or for which someone allowed it.
    pub commit_id: Option<String>,
    /// That of a secret of apps.
    pub environment: Option<AppEnvironment>,
}

/// Decrypted secret held transiently in host memory while provisioning an effect or fetch VM.
#[derive(Clone)]
pub(crate) struct DecryptedSecret {
    pub id: ProjectSecretId,
    pub name: String,
    pub kind: ProjectSecretKind,
    pub header_name: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub value: String,
    pub dry_run_value: Option<String>,
}

impl fmt::Debug for DecryptedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecryptedSecret")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("allowed_hosts", &self.allowed_hosts)
            .field("value", &"<redacted>")
            .finish()
    }
}

fn model_to_summary(row: project_secret::Model) -> ProjectSecretSummary {
    let allowed_hosts: Vec<String> = serde_json::from_value(row.allowed_hosts).unwrap_or_default();
    ProjectSecretSummary {
        id: row.id.into_string(),
        name: row.name,
        enters_vm: row.kind == ProjectSecretKind::File,
        kind: row.kind,
        header_name: row.header_name,
        allowed_hosts,
        availability: row.availability,
        has_dry_run_value: row.dry_run_value.as_deref().is_some_and(|v| !v.is_empty()),
        version: row.version,
        created_at: row.created_at,
        updated_at: row.updated_at,
        last_used_at: row.last_used_at,
    }
}

fn validate_secret_name(raw: &str) -> ApiResult<String> {
    let name = raw.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(ApiError::bad_request(
            "bad_secret_name",
            "Secret name must be 1..=64 characters",
        ));
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(ApiError::bad_request(
            "bad_secret_name",
            "Secret name must start with a letter or `_` and contain only ASCII letters, digits, `_`, or `-`",
        ));
    }
    Ok(name.to_owned())
}

/// Refuses a value that no secret of `kind` can have.
pub(crate) fn validate_value(kind: ProjectSecretKind, value: &str) -> ApiResult<()> {
    if value.is_empty() || value.len() > MAX_SECRET_VALUE_BYTES {
        return Err(ApiError::bad_request(
            "bad_secret_value",
            format!("Secret value must be 1..={MAX_SECRET_VALUE_BYTES} bytes"),
        ));
    }
    // What a header can have everywhere: the start of an effect or a request would fail with another one.
    let is_plain = |byte: u8| byte == b'\t' || (b' '..=b'~').contains(&byte);
    if kind == ProjectSecretKind::HttpHeader && !value.bytes().all(is_plain) {
        return Err(ApiError::bad_request(
            "bad_secret_value",
            "The value of an HTTP secret can only have ASCII characters, and no line breaks.",
        ));
    }
    Ok(())
}

pub(crate) fn validate_header_name(raw: Option<&str>) -> ApiResult<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let lc = raw.to_ascii_lowercase();
    if lc.len() > 128
        || !lc
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        || FORBIDDEN_HEADERS.contains(&lc.as_str())
    {
        return Err(ApiError::bad_request(
            "bad_header_name",
            format!("Invalid or forbidden HTTP header name {raw:?}"),
        ));
    }
    Ok(Some(lc))
}

pub(crate) fn validate_allowed_hosts(
    kind: ProjectSecretKind,
    raw: &[String],
) -> ApiResult<Vec<String>> {
    if kind == ProjectSecretKind::File && raw.iter().any(|entry| !entry.trim().is_empty()) {
        return Err(ApiError::bad_request(
            "hosts_not_enforced",
            "An effect reads a file secret itself, so hosts can't limit where it goes. Add the hosts that \
             it needs to the deploy hosts.",
        ));
    }
    if raw.len() > MAX_ALLOWED_HOSTS {
        return Err(ApiError::bad_request(
            "too_many_hosts",
            format!("At most {MAX_ALLOWED_HOSTS} allowed hosts per secret"),
        ));
    }
    let mut out = Vec::new();
    for entry in raw {
        let host = entry.trim();
        if host.is_empty() {
            continue;
        }
        let host = canonical_host_pattern(host).ok_or_else(|| {
            ApiError::bad_request(
                "bad_host_pattern",
                format!("Invalid allowed host pattern {entry:?}"),
            )
        })?;
        if !out.contains(&host) {
            out.push(host);
        }
    }
    if kind == ProjectSecretKind::HttpHeader && out.is_empty() {
        return Err(ApiError::bad_request(
            "missing_allowed_hosts",
            "HTTP secrets must declare at least one allowed host",
        ));
    }
    Ok(out)
}

/// The host and port to record for a use of a rule for `pattern`. Fetches use HTTPS, so the port is
/// 443 unless the pattern names another.
pub(crate) fn audit_host(pattern: &str) -> (&str, u16) {
    let (host, port) = split_pattern(pattern);
    (host, port.unwrap_or(443))
}

async fn maintained(state: &AppState, caller: &user::Model, path: &str) -> ApiResult<ProjectId> {
    let refusal = "Only project maintainers may manage project secrets";
    Ok(access::maintained(state, caller, path, refusal).await?.id)
}

pub(crate) async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<Vec<ProjectSecretSummary>> {
    let project_id = maintained(state, caller, path).await?;
    let rows = project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id))
        .order_by_asc(project_secret::Column::Name)
        .all(&state.db)
        .await?;
    Ok(rows.into_iter().map(model_to_summary).collect())
}

pub(crate) async fn upsert(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    input: UpsertProjectSecret,
) -> ApiResult<ProjectSecretSummary> {
    let project_id = maintained(state, caller, path).await?;
    let project = project_id.clone();
    let name = validate_secret_name(&input.name)?;
    validate_value(input.kind, &input.value)?;
    // Here, where the maintainer sees it, and not when the next effect cannot start.
    if input.kind == ProjectSecretKind::SshKey {
        shelter_effects::agent::parse_private_key(&input.value)
            .map_err(|err| ApiError::bad_request("bad_ssh_key", err.to_string()))?;
    }
    let header_name = if input.kind == ProjectSecretKind::HttpHeader {
        validate_header_name(input.header_name.as_deref())?
    } else {
        None
    };
    let allowed_hosts = validate_allowed_hosts(input.kind, &input.allowed_hosts)?;
    let availability = input
        .availability
        .unwrap_or(SecretAvailability::TrunkEffects);
    if availability == SecretAvailability::SourceFetch
        && input.kind != ProjectSecretKind::HttpHeader
    {
        return Err(ApiError::bad_request(
            "bad_secret_availability",
            "Source fetch availability is only supported for http_header secrets",
        ));
    }
    let dry_run_value = input
        .dry_run_value
        // A file keeps its last line break.
        .map(|value| {
            if input.kind == ProjectSecretKind::File {
                value
            } else {
                value.trim().to_owned()
            }
        })
        .filter(|value| !value.trim().is_empty());
    if let Some(value) = &dry_run_value {
        validate_value(input.kind, value)?;
    }
    let ciphertext = (state.secrets).encrypt(project_id.as_str(), input.value.as_bytes())?;
    let now = Utc::now();

    let txn = write_txn(&state.db).await?;
    let existing = project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Name.eq(&name))
        .one(&txn)
        .await?;
    let change = match &existing {
        Some(_) => AccessChange::Replaced,
        None => AccessChange::Set,
    };

    let had_sources = existing
        .as_ref()
        .is_some_and(|row| row.availability == SecretAvailability::SourceFetch);
    let saved = if let Some(row) = existing {
        let next_version = row.version.saturating_add(1);
        let mut active = row.into_active_model();
        active.kind = Set(input.kind);
        active.header_name = Set(header_name);
        active.allowed_hosts = Set(serde_json::json!(allowed_hosts));
        active.availability = Set(availability);
        active.ciphertext = Set(ciphertext);
        active.dry_run_value = Set(dry_run_value);
        active.version = Set(next_version);
        active.updated_at = Set(now);
        active.update(&txn).await?
    } else {
        let count = project_secret::Entity::find()
            .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
            .count(&txn)
            .await?;
        if count >= MAX_SECRETS_PER_PROJECT {
            return Err(ApiError::bad_request(
                "too_many_secrets",
                format!("A project may store at most {MAX_SECRETS_PER_PROJECT} secrets"),
            ));
        }
        project_secret::ActiveModel {
            id: Set(ProjectSecretId::new()),
            project_id: Set(project_id),
            name: Set(name),
            kind: Set(input.kind),
            header_name: Set(header_name),
            allowed_hosts: Set(serde_json::json!(allowed_hosts)),
            availability: Set(availability),
            ciphertext: Set(ciphertext),
            dry_run_value: Set(dry_run_value),
            version: Set(1),
            created_by_id: Set(Some(caller.id.clone())),
            created_at: Set(now),
            updated_at: Set(now),
            last_used_at: Set(None),
        }
        .insert(&txn)
        .await?
    };
    let name = Subject::Secret(&saved.name);
    record_change(&txn, &project, None, name, change, &caller.id).await?;
    txn.commit().await?;
    if had_sources {
        evict_source_bundles(state, &project).await?;
    }
    Ok(model_to_summary(saved))
}

pub(crate) async fn delete(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    name: &str,
) -> ApiResult<bool> {
    let project_id = maintained(state, caller, path).await?;
    let txn = write_txn(&state.db).await?;
    let res = project_secret::Entity::delete_many()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Name.eq(name))
        .exec(&txn)
        .await?;
    if res.rows_affected > 0 {
        let change = AccessChange::Deleted;
        let name = Subject::Secret(name);
        record_change(&txn, &project_id, None, name, change, &caller.id).await?;
    }
    txn.commit().await?;
    evict_source_bundles(state, &project_id).await?;
    Ok(res.rows_affected > 0)
}

/// Deletes the sources that this server fetched with credentials of `project`, whose secrets changed.
pub(crate) async fn evict_source_bundles(state: &AppState, project: &ProjectId) -> ApiResult<()> {
    let dir = ci_options::state_dir(&state.data_dir);
    let project = project.as_str().to_owned();
    let evict = move || guest::evict_source_bundles(&dir, &project);
    let evicted = tokio::task::spawn_blocking(evict).await;
    evicted.map_err(ApiError::internal)?.map_err(|error| {
        ApiError::internal(format!(
            "the secret was changed, but sources fetched with the old one are still cached: {error:#}"
        ))
    })
}

pub(crate) async fn list_audit(
    state: &AppState,
    caller: &user::Model,
    path: &str,
    limit: u64,
) -> ApiResult<Vec<SecretAuditSummary>> {
    let project_id = maintained(state, caller, path).await?;
    let rows = secret_audit_event::Entity::find()
        .find_also_related(user::Entity)
        .filter(secret_audit_event::Column::ProjectId.eq(project_id))
        .order_by_desc(secret_audit_event::Column::CreatedAt)
        .limit(limit.clamp(1, 200))
        .all(&state.db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|(r, actor)| SecretAuditSummary {
            id: r.id.into_string(),
            name: r.secret_name,
            job_id: r.job_id,
            host: r.host,
            port: r.port,
            action: r.action,
            hit_count: r.hit_count,
            created_at: r.created_at,
            actor: actor.map(|actor| actor.username),
            commit_id: r.commit_id,
            environment: r.environment,
        })
        .collect())
}

/// What someone did with a secret, or with a host of apps.
#[derive(Clone, Copy, Debug)]
pub(crate) enum AccessChange<'a> {
    Set,
    Replaced,
    Deleted,
    HostAllowed {
        allow_private: bool,
    },
    HostRemoved,
    /// They allowed it for the preview of this commit.
    Allowed(&'a str),
    /// They took that back.
    Withdrawn(&'a str),
}

/// What they did it with.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Subject<'a> {
    /// The name of a secret.
    Secret(&'a str),
    /// A canonical host with an optional port.
    Host(&'a str),
}

/// What someone did with the data of an app.
#[derive(Clone, Copy, Debug)]
pub(crate) enum DataChange {
    BackedUp,
    Restored,
    Downloaded,
    Deleted,
    Resized,
    /// Someone ended an app of this environment that was still storing its data.
    GivenUp(AppEnvironment),
}

/// Writes to the audit log what `actor` did with the data of the app of `project`, and with which backup.
pub(crate) async fn record_data(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    change: DataChange,
    backup: Option<&project_app_backup::Model>,
    actor: &UserId,
) -> Result<(), DbErr> {
    let action = match change {
        DataChange::BackedUp => "data_backed_up",
        DataChange::Restored => "data_restored",
        DataChange::Downloaded => "data_downloaded",
        DataChange::Deleted => "data_deleted",
        DataChange::Resized => "data_resized",
        DataChange::GivenUp(_) => "data_given_up",
    };
    let environment = match change {
        DataChange::GivenUp(environment) => environment,
        _ => AppEnvironment::Production,
    };
    let event = secret_audit_event::ActiveModel {
        id: Set(SecretAuditId::new()),
        project_id: Set(project.clone()),
        secret_id: Set(None),
        secret_name: Set(String::new()),
        job_id: Set(None),
        host: Set(String::new()),
        port: Set(0),
        action: Set(action.to_owned()),
        hit_count: Set(1),
        created_at: Set(Utc::now()),
        actor_id: Set(Some(actor.clone())),
        commit_id: Set(backup.and_then(|backup| backup.commit_id.clone())),
        environment: Set(Some(environment)),
        backup_id: Set(backup.map(|backup| backup.id.clone())),
    };
    event.insert(txn).await?;
    Ok(())
}

/// Writes to the audit log what `actor` did with `subject`, that of `environment` if it is one of apps. Without a
/// `secret_id`, which a deleted one can't have.
pub(crate) async fn record_change(
    txn: &impl ConnectionTrait,
    project: &ProjectId,
    environment: Option<AppEnvironment>,
    subject: Subject<'_>,
    change: AccessChange<'_>,
    actor: &UserId,
) -> Result<(), DbErr> {
    let (action, commit) = match change {
        AccessChange::Set => ("secret_set", None),
        AccessChange::Replaced => ("secret_replaced", None),
        AccessChange::Deleted => ("secret_deleted", None),
        AccessChange::HostAllowed {
            allow_private: false,
        } => ("host_allowed", None),
        AccessChange::HostAllowed {
            allow_private: true,
        } => ("private_host_allowed", None),
        AccessChange::HostRemoved => ("host_removed", None),
        AccessChange::Allowed(commit) => ("preview_allowed", Some(commit.to_owned())),
        AccessChange::Withdrawn(commit) => ("preview_withdrawn", Some(commit.to_owned())),
    };
    let (name, (host, port)) = match subject {
        Subject::Secret(name) => (name, ("", None)),
        Subject::Host(host) => ("", split_pattern(host)),
    };
    secret_audit_event::ActiveModel {
        id: Set(SecretAuditId::new()),
        project_id: Set(project.clone()),
        secret_id: Set(None),
        secret_name: Set(name.to_owned()),
        job_id: Set(None),
        host: Set(host.to_owned()),
        port: Set(port.unwrap_or(0).into()),
        action: Set(action.to_owned()),
        hit_count: Set(1),
        created_at: Set(Utc::now()),
        actor_id: Set(Some(actor.clone())),
        commit_id: Set(commit),
        environment: Set(environment),
        backup_id: Set(None),
    }
    .insert(txn)
    .await?;
    Ok(())
}

/// A use of a secret, for the audit log.
#[derive(Clone, Debug)]
pub(crate) struct SecretUse {
    pub secret_id: Option<ProjectSecretId>,
    /// The secret's name, or the ID of a certificate or key.
    pub name: String,
    pub host: String,
    pub port: u16,
    pub action: String,
    pub hits: u64,
}

/// The `action` of a secret in the audit log that a run had, when nobody could say whether it used it.
const USE_UNKNOWN: &str = "use_unknown";

/// The secrets that the effect `job` was given, by ID and name, until the audit log has what it used.
pub(crate) async fn given(
    db: &impl ConnectionTrait,
    job: i64,
) -> Result<Vec<(ProjectSecretId, String)>, DbErr> {
    let sql = "SELECT coalesce(effect_secrets, '[]') FROM sandbox_jobs WHERE id = ?";
    let given: Option<String> = scalar(db, sql, [job.into()]).await?;
    serde_json::from_str(given.as_deref().unwrap_or("[]"))
        .map_err(|error| DbErr::Json(error.to_string()))
}

/// Writes what the job `id` used to the audit log, in one transaction with its end, so that neither is there
/// without the other. Without `uses`, as its runner is lost, these are the secrets that it had.
pub(crate) async fn record_end(
    txn: &impl ConnectionTrait,
    id: i64,
    uses: Option<&[SecretUse]>,
) -> Result<(), DbErr> {
    let sql = "SELECT project_id FROM sandbox_jobs WHERE id = ?";
    let Some(project): Option<ProjectId> = scalar(txn, sql, [id.into()]).await? else {
        return Ok(());
    };
    if let Some(uses) = uses {
        record_uses(txn, Some(id), &project, uses).await?;
        let known = "UPDATE sandbox_jobs SET effect_secrets = NULL WHERE id = ?";
        txn.execute_raw(statement(known, [id.into()])).await?;
        return Ok(());
    }
    let unknown = given(txn, id).await?;
    let unknown = unknown.into_iter().map(|(id, name)| SecretUse {
        secret_id: Some(id),
        name,
        host: String::new(),
        port: 0,
        action: USE_UNKNOWN.to_owned(),
        hits: 0,
    });
    let unknown: Vec<SecretUse> = unknown.collect();
    record_uses(txn, Some(id), &project, &unknown).await
}

/// Writes what `job` used to the audit log, and when to the secrets.
pub(crate) async fn record_uses(
    db: &impl ConnectionTrait,
    job: Option<i64>,
    project: &ProjectId,
    uses: &[SecretUse],
) -> Result<(), DbErr> {
    for used in uses {
        let now = Utc::now();
        // The job may have outlived the secret.
        let secret = match &used.secret_id {
            Some(id) => project_secret::Entity::find_by_id(id.clone())
                .one(db)
                .await?
                .filter(|secret| secret.project_id == *project),
            None => None,
        };
        secret_audit_event::ActiveModel {
            id: Set(SecretAuditId::new()),
            project_id: Set(project.clone()),
            secret_id: Set(secret.as_ref().map(|secret| secret.id.clone())),
            secret_name: Set(used.name.clone()),
            job_id: Set(job),
            host: Set(used.host.clone()),
            port: Set(i32::from(used.port)),
            action: Set(used.action.clone()),
            hit_count: Set(i64::try_from(used.hits).unwrap_or(i64::MAX)),
            created_at: Set(now),
            actor_id: Set(None),
            commit_id: Set(None),
            environment: Set(None),
            backup_id: Set(None),
        }
        .insert(db)
        .await?;
        if let Some(secret) = secret.filter(|_| used.hits > 0) {
            let mut active = secret.into_active_model();
            active.last_used_at = Set(Some(now));
            active.update(db).await?;
        }
    }
    Ok(())
}

/// One decrypted HTTP header credential rule for a source fetch VM.
#[derive(Clone)]
pub(crate) struct ProjectFetchRule {
    /// Names the rule in the hits that the proxy counts.
    pub id: String,
    pub secret_id: ProjectSecretId,
    pub secret_name: String,
    pub host: String,
    pub header: String,
    pub value: String,
}

impl fmt::Debug for ProjectFetchRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectFetchRule")
            .field("secret_id", &self.secret_id)
            .field("secret_name", &self.secret_name)
            .field("host", &self.host)
            .field("header", &self.header)
            .field("value", &"<redacted>")
            .finish()
    }
}

/// Decrypted source-fetch credentials and cache isolation key for a project.
#[derive(Clone, Debug)]
pub(crate) struct ProjectFetchCredentials {
    pub cache_scope: String,
    pub rules: Vec<ProjectFetchRule>,
}

/// The host patterns of the secrets that [`fetch_credentials_for_project`] gives.
pub(crate) async fn source_fetch_hosts(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> ApiResult<Vec<String>> {
    let rows = source_fetch_rows(db, project_id).await?;
    let hosts = rows.into_iter().map(|row| allowed_hosts(row.allowed_hosts));
    Ok(hosts
        .collect::<anyhow::Result<Vec<_>>>()?
        .into_iter()
        .flatten()
        .collect())
}

fn allowed_hosts(json: serde_json::Value) -> anyhow::Result<Vec<String>> {
    serde_json::from_value(json).context("the stored hosts of a secret are invalid")
}

async fn source_fetch_rows(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> Result<Vec<project_secret::Model>, DbErr> {
    project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Kind.eq(ProjectSecretKind::HttpHeader))
        .filter(project_secret::Column::Availability.eq(SecretAvailability::SourceFetch))
        .order_by_asc(project_secret::Column::Name)
        .all(db)
        .await
}

/// Loads `HttpHeader` secrets marked [`SecretAvailability::SourceFetch`] for `project_id`,
/// producing host-side proxy rules and a deterministic version-bound `cache_scope` so credentialed
/// source bundles are strictly isolated per project and invalidated on secret rotation/deletion.
pub(crate) async fn fetch_credentials_for_project(
    state: &AppState,
    project_id: &ProjectId,
) -> anyhow::Result<Option<ProjectFetchCredentials>> {
    let rows = source_fetch_rows(&state.db, project_id).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let cache_scope = scope_of(project_id, &rows);
    let mut rules = Vec::new();
    for row in rows {
        let value = decrypt_text(&state.secrets, project_id.as_str(), &row.ciphertext)?;
        let header = row
            .header_name
            .unwrap_or_else(|| "authorization".to_owned());
        for host in allowed_hosts(row.allowed_hosts)? {
            rules.push(ProjectFetchRule {
                id: format!("{}:{}", row.id.as_str(), rules.len()),
                secret_id: row.id.clone(),
                secret_name: row.name.clone(),
                host,
                header: header.clone(),
                value: value.clone(),
            });
        }
    }
    if rules.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProjectFetchCredentials { cache_scope, rules }))
}

/// Names the sources fetched with the secrets `rows` of the project: its ID, and a hash that differs
/// after each change of one.
fn scope_of(project_id: &ProjectId, rows: &[project_secret::Model]) -> String {
    use sha2::Digest as _;
    let mut hash = sha2::Sha256::new();
    for row in rows {
        hash.update(row.id.as_str());
        hash.update(b":");
        hash.update(row.version.to_be_bytes());
    }
    let digest = hex::encode(hash.finalize());
    format!("{}:{digest}", project_id.as_str())
}

/// The [`ProjectFetchCredentials::cache_scope`] of the project now.
pub(crate) async fn source_fetch_scope(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> Result<Option<String>, DbErr> {
    let rows = source_fetch_rows(db, project_id).await?;
    Ok((!rows.is_empty()).then(|| scope_of(project_id, &rows)))
}

/// The uses of `credentials` that the proxy counted for a fetch, by the ID of the rule.
pub(crate) fn source_fetches(
    credentials: &ProjectFetchCredentials,
    hits: &BTreeMap<String, u64>,
) -> Vec<SecretUse> {
    let used = hits.iter().filter(|(_, hits)| **hits > 0);
    used.filter_map(|(id, &hits)| {
        let rule = credentials.rules.iter().find(|rule| rule.id == *id)?;
        let (host, port) = audit_host(&rule.host);
        Some(SecretUse {
            secret_id: Some(rule.secret_id.clone()),
            name: rule.secret_name.clone(),
            host: host.to_owned(),
            port,
            action: "source_fetch".to_owned(),
            hits,
        })
    })
    .collect()
}

/// Decrypts secrets of `project_id` available for a scheduled or trunk job.
pub(crate) async fn decrypt_for_job(
    state: &AppState,
    project_id: &ProjectId,
    scheduled: bool,
) -> anyhow::Result<Vec<DecryptedSecret>> {
    let mut query = project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()));
    if scheduled {
        query = query
            .filter(project_secret::Column::Availability.eq(SecretAvailability::TrunkAndScheduled));
    } else {
        query = query.filter(project_secret::Column::Availability.is_in([
            SecretAvailability::TrunkEffects,
            SecretAvailability::TrunkAndScheduled,
        ]));
    }
    let rows = query
        .order_by_asc(project_secret::Column::Name)
        .all(&state.db)
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let value = decrypt_text(&state.secrets, project_id.as_str(), &row.ciphertext)?;
        let allowed_hosts = allowed_hosts(row.allowed_hosts)?;
        out.push(DecryptedSecret {
            id: row.id,
            name: row.name,
            kind: row.kind,
            header_name: row.header_name,
            allowed_hosts,
            value,
            dry_run_value: row.dry_run_value,
        });
    }
    Ok(out)
}

#[treat::rpc(browser)]
pub async fn project_secrets(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<ProjectSecretSummary>> {
    list(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn upsert_project_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpsertProjectSecret,
) -> ApiResult<ProjectSecretSummary> {
    upsert(state, viewer.user(), &path, input).await
}

#[treat::rpc(browser)]
pub async fn delete_project_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    name: String,
) -> ApiResult<bool> {
    delete(state, viewer.user(), &path, &name).await
}

#[treat::rpc(browser)]
pub async fn project_secret_audit(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<u64>,
) -> ApiResult<Vec<SecretAuditSummary>> {
    list_audit(state, viewer.user(), &path, limit.unwrap_or(50)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::TestStore;
    use crate::tests::fixture::ProjectFixture;
    use shelter_testing::assert_contains;

    #[test]
    fn vault_binds_ciphertext_to_project_id_aad() {
        let vault = SecretVault::from_seed([42u8; 32]);
        let p1 = ProjectId::new();
        let p2 = ProjectId::new();
        let ct = vault.encrypt(p1.as_str(), b"super-secret-token").unwrap();
        assert_eq!(
            vault.decrypt(p1.as_str(), &ct).unwrap(),
            b"super-secret-token"
        );
        // Cross-project decryption with another project_id AAD must fail.
        assert!(vault.decrypt(p2.as_str(), &ct).is_err());
        // Tampered ciphertext must fail.
        let mut bad = ct.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(vault.decrypt(p1.as_str(), &bad).is_err());
    }

    #[test]
    fn only_secrets_that_stay_outside_have_hosts() {
        let hosts = ["web1.example".to_owned()];
        for (kind, taken) in [
            (ProjectSecretKind::HttpHeader, true),
            (ProjectSecretKind::SshKey, true),
            (ProjectSecretKind::File, false),
        ] {
            assert_eq!(validate_allowed_hosts(kind, &hosts).is_ok(), taken);
        }
        assert!(validate_allowed_hosts(ProjectSecretKind::File, &[" ".into()]).is_ok());
    }

    #[test]
    fn patterns_cover_what_the_proxy_matches() {
        for (pattern, host, port, covers) in [
            ("gitlab.com", "gitlab.com", 443, true),
            ("gitlab.com", "gitlab.com", 8443, false),
            ("git.corp:8443", "git.corp", 8443, true),
            ("git.corp:8443", "git.corp", 443, false),
            ("*.corp", "git.corp", 443, true),
            ("*.corp", "corp", 443, false),
            ("*.corp", "evilcorp", 443, false),
            ("[::1]:8080", "::1", 8080, true),
        ] {
            assert_eq!(
                shelter_proto::host_pattern::covers(pattern, host, port),
                covers,
                "{pattern} {host}:{port}"
            );
            #[cfg(all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            {
                let playpen: playpen::egress::HostPattern = pattern.parse().unwrap();
                assert_eq!(playpen.matches(host, port), covers, "{pattern} in Playpen");
            }
        }
        assert_eq!(audit_host("git.corp:8443"), ("git.corp", 8443));
        assert_eq!(audit_host("gitlab.com"), ("gitlab.com", 443));
    }

    /// Settings and Playpen, which gets the patterns when an effect starts, take the same ones.
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[test]
    fn host_patterns_are_those_of_playpen() {
        use playpen::egress::HostPattern;
        let mut taken = Vec::new();
        for host in [
            "web1.example.com",
            "Web1.Example.COM.",
            "localhost",
            "a_b.example",
            "-a.example",
            "a-",
            "10.0.0.1",
            "10.0.0",
            "127.1",
            "1.2.3.4.5",
            "0x7f.1",
            "x.0x7f",
            "2130706433",
            "1.2.3.0x4",
            "::1",
            "[::1]",
            "[0:0::1]",
            "[::1",
            "::ffff:1.2.3.4",
            "[1.2.3.4]",
            "[]",
            "a:b:c",
            "",
            ".",
            "..",
            "a..b",
            ".a",
            "a b",
            "a/b",
            "u@h",
            "a*.b",
            "é.example",
            "x.123",
            &"a".repeat(63),
            &"a".repeat(64),
            &["a"; 127].join("."),
            &["a"; 128].join("."),
        ] {
            for host in [host.to_owned(), format!("*.{host}")] {
                for port in ["", ":22", ":0", ":65536", ":", ":+22", ":x"] {
                    let pattern = format!("{host}{port}");
                    let read = pattern.parse::<HostPattern>().ok();
                    let ours = canonical_host_pattern(&pattern);
                    let canonical = ours
                        .as_ref()
                        .map(|ours| ours.parse::<HostPattern>().unwrap());
                    assert_eq!(canonical, read, "{pattern:?}");
                    taken.extend(ours);
                }
            }
        }
        assert!(
            taken.contains(&"[::1]:22".to_owned()) && taken.contains(&"*.localhost".to_owned())
        );
        for every in ["*", "*:22"] {
            assert!(every.parse::<HostPattern>().is_ok());
            assert_eq!(canonical_host_pattern(every), None);
        }
    }

    #[tokio::test]
    async fn only_a_new_server_makes_a_key() {
        let store = TestStore::new().await;
        let db = db::connect_sqlite(store.storage.pool().clone());
        let dir = shelter_testing::temp_dir();
        let key = dir.path().join(KEY_FILE);
        let open = async || SecretVault::open(dir.path(), &db).await;
        open().await.unwrap();
        let kept = std::fs::read(&key).unwrap();
        open().await.unwrap();
        // Nothing is encrypted yet, and nobody has signed in.
        std::fs::remove_file(&key).unwrap();
        assert_contains(&open().await.unwrap_err().to_string(), "is missing");
        assert!(!key.exists());
        std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
        assert_contains(&open().await.unwrap_err().to_string(), "another key");
        std::fs::write(&key, kept).unwrap();
        open().await.unwrap();
    }

    /// As after an update from a version that did not note the key.
    #[tokio::test]
    async fn a_server_with_projects_needs_the_key_that_it_had() {
        let f = ProjectFixture::new("alice/deploy").await;
        let dir = shelter_testing::temp_dir();
        let key = dir.path().join(KEY_FILE);
        let open = async || SecretVault::open(dir.path(), &f.state.db).await;
        assert_contains(&open().await.unwrap_err().to_string(), "is missing");
        assert!(!key.exists());
        std::fs::write(&key, format!("{}\n", "07".repeat(32))).unwrap();
        open().await.unwrap();
        // From now on, it is known.
        std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
        assert_contains(&open().await.unwrap_err().to_string(), "another key");
    }

    #[tokio::test]
    async fn a_missing_key_with_encrypted_rows_is_not_replaced() {
        let f = ProjectFixture::new("alice/deploy").await;
        let dir = shelter_testing::temp_dir();
        std::fs::write(dir.path().join(KEY_FILE), format!("{}\n", "07".repeat(32))).unwrap();
        let vault = SecretVault::from_seed([7; 32]);
        let project = rows::project_id(&*f.project().await);
        let ciphertext = vault.encrypt(project.as_str(), b"value").unwrap();
        project_secret::ActiveModel {
            id: Set(ProjectSecretId::new()),
            project_id: Set(project),
            name: Set("TOKEN".into()),
            kind: Set(ProjectSecretKind::File),
            header_name: Set(None),
            allowed_hosts: Set(serde_json::json!([])),
            availability: Set(SecretAvailability::TrunkEffects),
            ciphertext: Set(ciphertext),
            dry_run_value: Set(None),
            version: Set(1),
            created_by_id: Set(None),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            last_used_at: Set(None),
        }
        .insert(&f.state.db)
        .await
        .unwrap();
        SecretVault::open(dir.path(), &f.state.db).await.unwrap();

        let key = dir.path().join(KEY_FILE);
        let kept = std::fs::read(&key).unwrap();
        std::fs::remove_file(&key).unwrap();
        let error = async || {
            let opened = SecretVault::open(dir.path(), &f.state.db).await;
            opened.err().unwrap().to_string()
        };
        assert_contains(&error().await, "is missing");
        assert!(!key.exists());
        std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
        assert_contains(&error().await, "another key");
        std::fs::write(&key, kept).unwrap();
        SecretVault::open(dir.path(), &f.state.db).await.unwrap();
    }

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    #[tokio::test]
    async fn a_changed_or_deleted_fetch_secret_drops_the_sources_it_fetched() {
        let f = ProjectFixture::new("alice/deploy").await;
        let path = f.path;
        let project = rows::project_id(&*f.project().await);
        let bundles = ci_options::state_dir(&f.state.data_dir).join("dependency-bundles");
        std::fs::create_dir_all(&bundles).unwrap();
        let mine = bundles.join(format!("private-{project}-aa-bb.tar"));
        let other = bundles.join(format!("private-{}-aa-bb.tar", ProjectId::new()));
        std::fs::write(&other, "x").unwrap();
        let save = async |value: &str| {
            let secret = UpsertProjectSecret {
                allowed_hosts: vec!["git.example.org".into()],
                availability: Some(SecretAvailability::SourceFetch),
                ..secret("GIT", ProjectSecretKind::HttpHeader, value)
            };
            upsert(&f.state, &f.alice.user, path, secret).await.unwrap();
        };
        save("one-token").await;
        std::fs::write(&mine, "x").unwrap();
        save("two-token").await;
        assert!(!mine.exists());
        std::fs::write(&mine, "x").unwrap();
        assert!(delete(&f.state, &f.alice.user, path, "GIT").await.unwrap());
        assert!(!mine.exists());
        assert!(other.exists());
    }

    /// What someone enters for a secret of effects without hosts.
    fn secret(name: &str, kind: ProjectSecretKind, value: &str) -> UpsertProjectSecret {
        UpsertProjectSecret {
            name: name.into(),
            kind,
            header_name: None,
            allowed_hosts: vec![],
            availability: Some(SecretAvailability::TrunkEffects),
            value: value.into(),
            dry_run_value: None,
        }
    }

    #[tokio::test]
    async fn write_only_secret_crud_auth_and_audit() {
        let f = ProjectFixture::new("alice/deploy").await;
        let path = f.path;
        let project_id = rows::project_id(&*f.project().await);
        let save = async |secret| upsert(&f.state, &f.alice.user, path, secret).await;

        // Non-maintainer (bob) is forbidden.
        let err = list(&f.state, &f.bob.user, path).await.unwrap_err();
        assert_eq!(err.code, "forbidden");

        // Wildcard `*` host is rejected for secrets.
        let any_host = UpsertProjectSecret {
            header_name: Some("authorization".into()),
            allowed_hosts: vec!["*".into()],
            ..secret("API_TOKEN", ProjectSecretKind::HttpHeader, "real-secret")
        };
        assert_eq!(save(any_host).await.unwrap_err().code, "bad_host_pattern");
        // So is a key that no effect could use, as a single-line field would leave it.
        let key =
            "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1r -----END OPENSSH PRIVATE KEY-----";
        let one_line = UpsertProjectSecret {
            allowed_hosts: vec!["web1.example.com".into()],
            ..secret("DEPLOY_KEY", ProjectSecretKind::SshKey, key)
        };
        assert_eq!(save(one_line).await.unwrap_err().code, "bad_ssh_key");

        // Maintainer creates an HTTP secret + a File secret.
        let http_sec = UpsertProjectSecret {
            header_name: Some("Authorization".into()),
            allowed_hosts: vec!["api.example.com".into(), "deploy.tailnet.ts.net:443".into()],
            dry_run_value: Some("Bearer dry-token".into()),
            ..secret(
                "API_TOKEN",
                ProjectSecretKind::HttpHeader,
                "Bearer real-token-1",
            )
        };
        let http_sec = save(http_sec).await.unwrap();
        assert_eq!(http_sec.version, 1);
        assert!(!http_sec.enters_vm);
        assert!(http_sec.has_dry_run_value);
        assert_eq!(http_sec.header_name.as_deref(), Some("authorization"));

        let credentials = "[default]\naws_secret_access_key=abc";
        let file_sec = UpsertProjectSecret {
            availability: Some(SecretAvailability::TrunkAndScheduled),
            ..secret("AWS_CREDS", ProjectSecretKind::File, credentials)
        };
        assert!(save(file_sec).await.unwrap().enters_vm);

        // Replacing bumps version and never leaks value in summary.
        let updated = UpsertProjectSecret {
            header_name: Some("authorization".into()),
            allowed_hosts: vec!["api.example.com".into()],
            ..secret(
                "API_TOKEN",
                ProjectSecretKind::HttpHeader,
                "Bearer real-token-2",
            )
        };
        let updated = save(updated).await.unwrap();
        assert_eq!(updated.version, 2);
        assert!(!format!("{updated:?}").contains("real-token-2"));

        // Decryption for trunk gets both; scheduled gets only TrunkAndScheduled.
        let trunk_secs = decrypt_for_job(&f.state, &project_id, false).await.unwrap();
        assert_eq!(trunk_secs.len(), 2);
        let api_dec = trunk_secs.iter().find(|s| s.name == "API_TOKEN").unwrap();
        assert_eq!(api_dec.value, "Bearer real-token-2");
        assert!(!format!("{api_dec:?}").contains("real-token-2"));

        let sched_secs = decrypt_for_job(&f.state, &project_id, true).await.unwrap();
        assert_eq!(sched_secs.len(), 1);
        assert_eq!(sched_secs[0].name, "AWS_CREDS");

        // Record audit event and verify last_used_at updates.
        let used = SecretUse {
            secret_id: Some(api_dec.id.clone()),
            name: api_dec.name.clone(),
            host: "api.example.com".into(),
            port: 443,
            action: "authorization".into(),
            hits: 3,
        };
        record_uses(&f.state.db, Some(99), &project_id, &[used])
            .await
            .unwrap();
        let audit = list_audit(&f.state, &f.alice.user, path, 10).await.unwrap();
        let actions: Vec<&str> = audit.iter().map(|row| &*row.action).collect();
        let expected = [
            "authorization",
            "secret_replaced",
            "secret_set",
            "secret_set",
        ];
        assert_eq!(actions, expected);
        assert_eq!(audit[0].hit_count, 3);
        let listed = list(&f.state, &f.alice.user, path).await.unwrap();
        assert!(
            listed
                .iter()
                .find(|s| s.name == "API_TOKEN")
                .unwrap()
                .last_used_at
                .is_some()
        );

        // Delete removes secret while preserving audit history.
        assert!(
            delete(&f.state, &f.alice.user, path, "API_TOKEN")
                .await
                .unwrap()
        );
        assert_eq!(list(&f.state, &f.alice.user, path).await.unwrap().len(), 1);
        assert_eq!(
            list_audit(&f.state, &f.alice.user, path, 10)
                .await
                .unwrap()
                .len(),
            5
        );
    }
}
