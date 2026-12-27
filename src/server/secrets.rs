//! Per-project write-only secrets encrypted at rest with `secrets.key` (AES-256-GCM with
//! `project_id` as associated data) and secret-use audit logging (`agent-docs/nix-forge-plan.md` §1).

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context as _, ensure};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _, QueryOrder as _, QuerySelect as _,
    Set,
};
use shelter_proto::host_pattern::{canonical_host_pattern, split_pattern};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::guest;
use crate::server::ci_options;
use crate::server::entities::{project_secret, project_ssh_ca_key, secret_audit_event, user};
use crate::server::enums::{ProjectSecretKind, SecretAvailability};
use crate::server::error::{ApiError, ApiResult};
use crate::server::key_file;
use crate::server::projects::can_maintain;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, ProjectSecretId, SecretAuditId};

const KEY_FILE: &str = "secrets.key";
/// Envelope format byte for AES-256-GCM (1-byte version + 12-byte nonce + ciphertext+tag).
const ENVELOPE_V1: u8 = 0x01;
const NONCE_LEN: usize = 12;
const MAX_SECRET_VALUE_BYTES: usize = 64 << 10;
const MAX_ALLOWED_HOSTS: usize = 32;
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
    /// The vault with the key in `data_dir`. Creates the key only while `db` holds nothing that a
    /// key encrypted: a new one can't read what is there, and would hide that the old one is lost.
    pub async fn open(data_dir: &Path, db: &DatabaseConnection) -> anyhow::Result<Self> {
        let path = data_dir.join(KEY_FILE);
        let secrets = project_secret::Entity::find()
            .select_only()
            .columns([
                project_secret::Column::ProjectId,
                project_secret::Column::Ciphertext,
            ])
            .into_tuple::<(ProjectId, Vec<u8>)>()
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
        let remedy = "restore the file from the backup that belongs to this database, or see \
                      \"Project secrets key\" in docs/operations.md if there is none";
        let encrypted = secrets.len() + ca_keys.len();
        ensure!(
            encrypted == 0 || path.try_exists()?,
            "{} is missing, but the database has {encrypted} project secrets and SSH CA keys that \
             only it can decrypt; {remedy}",
            path.display()
        );
        let file = key_file::load_or_create(&path)?;
        if file.created {
            tracing::info!(path = %path.display(), "created persistent project secrets key; back it up");
        }
        let vault = Self { key: file.key };
        ensure!(
            encrypted == 0
                || secrets
                    .iter()
                    .chain(&ca_keys)
                    .any(|(project, row)| vault.decrypt(project, row).is_ok()),
            "{} can't decrypt any of the {encrypted} project secrets and SSH CA keys in the \
             database; {remedy}",
            path.display()
        );
        Ok(vault)
    }

    #[cfg(test)]
    pub(crate) fn from_seed(key: [u8; 32]) -> Self {
        Self { key }
    }

    /// Encrypts `plaintext` bound to `project_id` as AAD.
    pub fn encrypt(&self, project_id: &ProjectId, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes).context("generate random AEAD nonce")?;
        let cipher = Aes256Gcm::new_from_slice(&self.key).expect("32-byte key");
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: project_id.as_str().as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("secret encryption failed"))?;
        let mut out = Vec::with_capacity(1 + NONCE_LEN + ciphertext.len());
        out.push(ENVELOPE_V1);
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts `envelope` verifying `project_id` AAD.
    pub fn decrypt(&self, project_id: &ProjectId, envelope: &[u8]) -> anyhow::Result<Vec<u8>> {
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
                    aad: project_id.as_str().as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("secret authentication failed"))
    }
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

/// Audit log entry showing when a job used a project secret.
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
}

/// Decrypted secret held transiently in host memory while provisioning an effect or fetch VM.
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct DecryptedSecret {
    pub id: ProjectSecretId,
    pub name: String,
    pub kind: ProjectSecretKind,
    pub header_name: Option<String>,
    pub allowed_hosts: Vec<String>,
    pub availability: SecretAvailability,
    pub value: String,
    pub dry_run_value: Option<String>,
    pub version: i32,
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

fn validate_header_name(raw: Option<&str>) -> ApiResult<Option<String>> {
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

fn validate_allowed_hosts(kind: ProjectSecretKind, raw: &[String]) -> ApiResult<Vec<String>> {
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

async fn require_maintainer(
    state: &AppState,
    caller: &user::Model,
    path: &str,
) -> ApiResult<ProjectId> {
    let project = access::readable(&state.db, &caller.id, path).await?;
    if !can_maintain(&state.db, &project.id, caller).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers may manage project secrets",
        ));
    }
    Ok(project.id)
}

pub(crate) async fn list(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
) -> ApiResult<Vec<ProjectSecretSummary>> {
    let project_id = require_maintainer(state, caller, path.as_str()).await?;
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
    path: &ProjectPath,
    input: UpsertProjectSecret,
) -> ApiResult<ProjectSecretSummary> {
    let project_id = require_maintainer(state, caller, path.as_str()).await?;
    let project = project_id.clone();
    let name = validate_secret_name(&input.name)?;
    if input.value.is_empty() || input.value.len() > MAX_SECRET_VALUE_BYTES {
        return Err(ApiError::bad_request(
            "bad_secret_value",
            format!("Secret value must be 1..={MAX_SECRET_VALUE_BYTES} bytes"),
        ));
    }
    if input.kind == ProjectSecretKind::HttpHeader
        && input.value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0))
    {
        return Err(ApiError::bad_request(
            "bad_secret_value",
            "HTTP secret value cannot contain CR, LF, or NUL bytes",
        ));
    }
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
    let ciphertext = state
        .secrets
        .encrypt(&project_id, input.value.as_bytes())
        .map_err(ApiError::from)?;
    let now = Utc::now();

    let existing = project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Name.eq(&name))
        .one(&state.db)
        .await?;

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
        active.update(&state.db).await?
    } else {
        let count = project_secret::Entity::find()
            .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
            .all(&state.db)
            .await?
            .len() as u64;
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
        .insert(&state.db)
        .await?
    };
    if had_sources {
        evict_source_bundles(state, &project).await?;
    }
    Ok(model_to_summary(saved))
}

pub(crate) async fn delete(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    name: &str,
) -> ApiResult<bool> {
    let project_id = require_maintainer(state, caller, path.as_str()).await?;
    let res = project_secret::Entity::delete_many()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Name.eq(name))
        .exec(&state.db)
        .await?;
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
    path: &ProjectPath,
    limit: u64,
) -> ApiResult<Vec<SecretAuditSummary>> {
    let project_id = require_maintainer(state, caller, path.as_str()).await?;
    let rows = secret_audit_event::Entity::find()
        .filter(secret_audit_event::Column::ProjectId.eq(project_id))
        .order_by_desc(secret_audit_event::Column::CreatedAt)
        .limit(limit.clamp(1, 200))
        .all(&state.db)
        .await?;
    Ok(rows
        .into_iter()
        .map(|r| SecretAuditSummary {
            id: r.id.into_string(),
            name: r.secret_name,
            job_id: r.job_id,
            host: r.host,
            port: r.port,
            action: r.action,
            hit_count: r.hit_count,
            created_at: r.created_at,
        })
        .collect())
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

/// Writes what `job` used to the audit log. In one transaction with the end of the job, so that neither
/// is there without the other.
pub(crate) async fn record_uses(
    db: &impl ConnectionTrait,
    job: Option<i64>,
    project: &ProjectId,
    uses: &[SecretUse],
) -> Result<(), DbErr> {
    for used in uses {
        let secret = used.secret_id.as_ref();
        let (host, port, action) = (&used.host, used.port, &used.action);
        record_audit_event(
            db, project, secret, &used.name, job, host, port, action, used.hits,
        )
        .await?;
    }
    Ok(())
}

/// Records secret usage (from Playpen's `CredentialEvent`s / `credential_hits` or SSH agent logs)
/// and updates `last_used_at` on the secret row.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_audit_event(
    db: &impl ConnectionTrait,
    project_id: &ProjectId,
    secret_id: Option<&ProjectSecretId>,
    secret_name: &str,
    job_id: Option<i64>,
    host: &str,
    port: u16,
    action: &str,
    hit_count: u64,
) -> Result<(), DbErr> {
    let now = Utc::now();
    // The job may have outlived the secret.
    let secret = match secret_id {
        Some(id) => project_secret::Entity::find_by_id(id.clone())
            .one(db)
            .await?
            .filter(|secret| secret.project_id == *project_id),
        None => None,
    };
    secret_audit_event::ActiveModel {
        id: Set(SecretAuditId::new()),
        project_id: Set(project_id.clone()),
        secret_id: Set(secret.as_ref().map(|secret| secret.id.clone())),
        secret_name: Set(secret_name.to_owned()),
        job_id: Set(job_id),
        host: Set(host.to_owned()),
        port: Set(i32::from(port)),
        action: Set(action.to_owned()),
        hit_count: Set(i64::try_from(hit_count).unwrap_or(i64::MAX)),
        created_at: Set(now),
    }
    .insert(db)
    .await?;
    if let Some(secret) = secret {
        let mut active = secret.into_active_model();
        active.last_used_at = Set(Some(now));
        active.update(db).await?;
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
        let plain_bytes = state.secrets.decrypt(project_id, &row.ciphertext)?;
        let value = String::from_utf8(plain_bytes).context("decrypted secret is not UTF-8")?;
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
        let plain_bytes = state.secrets.decrypt(project_id, &row.ciphertext)?;
        let value = String::from_utf8(plain_bytes).context("decrypted secret is not UTF-8")?;
        let allowed_hosts = allowed_hosts(row.allowed_hosts)?;
        out.push(DecryptedSecret {
            id: row.id,
            name: row.name,
            kind: row.kind,
            header_name: row.header_name,
            allowed_hosts,
            availability: row.availability,
            value,
            dry_run_value: row.dry_run_value,
            version: row.version,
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
    let path = ProjectPath::parse(&path)
        .ok_or_else(|| ApiError::bad_request("bad_project_path", "Invalid project path"))?;
    list(state, viewer.user(), &path).await
}

#[treat::rpc(browser)]
pub async fn upsert_project_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpsertProjectSecret,
) -> ApiResult<ProjectSecretSummary> {
    let path = ProjectPath::parse(&path)
        .ok_or_else(|| ApiError::bad_request("bad_project_path", "Invalid project path"))?;
    upsert(state, viewer.user(), &path, input).await
}

#[treat::rpc(browser)]
pub async fn delete_project_secret(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    name: String,
) -> ApiResult<bool> {
    let path = ProjectPath::parse(&path)
        .ok_or_else(|| ApiError::bad_request("bad_project_path", "Invalid project path"))?;
    delete(state, viewer.user(), &path, &name).await
}

#[treat::rpc(browser)]
pub async fn project_secret_audit(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<u64>,
) -> ApiResult<Vec<SecretAuditSummary>> {
    let path = ProjectPath::parse(&path)
        .ok_or_else(|| ApiError::bad_request("bad_project_path", "Invalid project path"))?;
    list_audit(state, viewer.user(), &path, limit.unwrap_or(50)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;

    #[test]
    fn vault_binds_ciphertext_to_project_id_aad() {
        let vault = SecretVault::from_seed([42u8; 32]);
        let p1 = ProjectId::new();
        let p2 = ProjectId::new();
        let ct = vault.encrypt(&p1, b"super-secret-token").unwrap();
        assert_eq!(vault.decrypt(&p1, &ct).unwrap(), b"super-secret-token");
        // Cross-project decryption with another project_id AAD must fail.
        assert!(vault.decrypt(&p2, &ct).is_err());
        // Tampered ciphertext must fail.
        let mut bad = ct.clone();
        *bad.last_mut().unwrap() ^= 0xff;
        assert!(vault.decrypt(&p1, &bad).is_err());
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
    async fn a_missing_key_with_encrypted_rows_is_not_replaced() {
        let f = ProjectFixture::new("alice/deploy").await;
        let dir = tempfile::tempdir().unwrap();
        // Nothing is encrypted yet.
        let vault = SecretVault::open(dir.path(), &f.state.db).await.unwrap();
        let project = rows::project_id(&*f.project().await);
        let ciphertext = vault.encrypt(&project, b"value").unwrap();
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
        let error = SecretVault::open(dir.path(), &f.state.db)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("is missing"), "{error}");
        assert!(!key.exists());
        std::fs::write(&key, format!("{}\n", "00".repeat(32))).unwrap();
        let error = SecretVault::open(dir.path(), &f.state.db)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains("can't decrypt"), "{error}");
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
        let path = f.project_path();
        let project = rows::project_id(&*f.project().await);
        let bundles = ci_options::state_dir(&f.state.data_dir).join("dependency-bundles");
        std::fs::create_dir_all(&bundles).unwrap();
        let mine = bundles.join(format!("private-v2-{project}-aa-bb.tar"));
        let other = bundles.join(format!("private-v2-{}-aa-bb.tar", ProjectId::new()));
        std::fs::write(&other, "x").unwrap();
        let save = async |value: &str| {
            let secret = UpsertProjectSecret {
                name: "GIT".into(),
                kind: ProjectSecretKind::HttpHeader,
                header_name: None,
                allowed_hosts: vec!["git.example.org".into()],
                availability: Some(SecretAvailability::SourceFetch),
                value: value.into(),
                dry_run_value: None,
            };
            upsert(&f.state, &f.alice.user, &path, secret)
                .await
                .unwrap();
        };
        save("one-token").await;
        std::fs::write(&mine, "x").unwrap();
        save("two-token").await;
        assert!(!mine.exists());
        std::fs::write(&mine, "x").unwrap();
        assert!(delete(&f.state, &f.alice.user, &path, "GIT").await.unwrap());
        assert!(!mine.exists());
        assert!(other.exists());
    }

    #[tokio::test]
    async fn write_only_secret_crud_auth_and_audit() {
        let f = ProjectFixture::new("alice/deploy").await;
        let path = f.project_path();
        let project_id = rows::project_id(&*f.project().await);

        // Non-maintainer (bob) is forbidden.
        let err = list(&f.state, &f.bob.user, &path).await.unwrap_err();
        assert_eq!(err.code, "forbidden");

        // Wildcard `*` host is rejected for secrets.
        let bad = upsert(
            &f.state,
            &f.alice.user,
            &path,
            UpsertProjectSecret {
                name: "API_TOKEN".into(),
                kind: ProjectSecretKind::HttpHeader,
                header_name: Some("authorization".into()),
                allowed_hosts: vec!["*".into()],
                availability: Some(SecretAvailability::TrunkEffects),
                value: "real-secret".into(),
                dry_run_value: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(bad.code, "bad_host_pattern");
        // So is a key that no effect could use, as a single-line field would leave it.
        let bad = upsert(
            &f.state,
            &f.alice.user,
            &path,
            UpsertProjectSecret {
                name: "DEPLOY_KEY".into(),
                kind: ProjectSecretKind::SshKey,
                header_name: None,
                allowed_hosts: vec!["web1.example.com".into()],
                availability: Some(SecretAvailability::TrunkEffects),
                value: "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1r -----END OPENSSH PRIVATE KEY-----".into(),
                dry_run_value: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(bad.code, "bad_ssh_key");

        // Maintainer creates an HTTP secret + a File secret.
        let http_sec = upsert(
            &f.state,
            &f.alice.user,
            &path,
            UpsertProjectSecret {
                name: "API_TOKEN".into(),
                kind: ProjectSecretKind::HttpHeader,
                header_name: Some("Authorization".into()),
                allowed_hosts: vec!["api.example.com".into(), "deploy.tailnet.ts.net:443".into()],
                availability: Some(SecretAvailability::TrunkEffects),
                value: "Bearer real-token-1".into(),
                dry_run_value: Some("Bearer dry-token".into()),
            },
        )
        .await
        .unwrap();
        assert_eq!(http_sec.version, 1);
        assert!(!http_sec.enters_vm);
        assert!(http_sec.has_dry_run_value);
        assert_eq!(http_sec.header_name.as_deref(), Some("authorization"));

        let file_sec = upsert(
            &f.state,
            &f.alice.user,
            &path,
            UpsertProjectSecret {
                name: "AWS_CREDS".into(),
                kind: ProjectSecretKind::File,
                header_name: None,
                allowed_hosts: vec![],
                availability: Some(SecretAvailability::TrunkAndScheduled),
                value: "[default]\naws_secret_access_key=abc".into(),
                dry_run_value: None,
            },
        )
        .await
        .unwrap();
        assert!(file_sec.enters_vm);

        // Replacing bumps version and never leaks value in summary.
        let updated = upsert(
            &f.state,
            &f.alice.user,
            &path,
            UpsertProjectSecret {
                name: "API_TOKEN".into(),
                kind: ProjectSecretKind::HttpHeader,
                header_name: Some("authorization".into()),
                allowed_hosts: vec!["api.example.com".into()],
                availability: Some(SecretAvailability::TrunkEffects),
                value: "Bearer real-token-2".into(),
                dry_run_value: None,
            },
        )
        .await
        .unwrap();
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
        record_audit_event(
            &f.state.db,
            &project_id,
            Some(&api_dec.id),
            &api_dec.name,
            Some(99),
            "api.example.com",
            443,
            "authorization",
            3,
        )
        .await
        .unwrap();
        let audit = list_audit(&f.state, &f.alice.user, &path, 10)
            .await
            .unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].hit_count, 3);
        let listed = list(&f.state, &f.alice.user, &path).await.unwrap();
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
            delete(&f.state, &f.alice.user, &path, "API_TOKEN")
                .await
                .unwrap()
        );
        assert_eq!(list(&f.state, &f.alice.user, &path).await.unwrap().len(), 1);
        assert_eq!(
            list_audit(&f.state, &f.alice.user, &path, 10)
                .await
                .unwrap()
                .len(),
            1
        );
    }
}
