//! Per-project write-only secrets encrypted at rest with `secrets.key` (AES-256-GCM with
//! `project_id` as associated data) and secret-use audit logging (`agent-docs/nix-forge-plan.md` §1).

use std::fmt;
use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context as _, ensure};
use chrono::{DateTime, Utc};
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, EntityTrait as _, IntoActiveModel as _,
    QueryFilter as _, QueryOrder as _, QuerySelect as _, Set,
};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::{project_secret, secret_audit_event, user};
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
    pub fn open(data_dir: &Path) -> anyhow::Result<Self> {
        let path = data_dir.join(KEY_FILE);
        let file = key_file::load_or_create(&path)?;
        if file.created {
            tracing::info!(path = %path.display(), "created persistent project secrets key");
        }
        Ok(Self { key: file.key })
    }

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
    if raw.len() > MAX_ALLOWED_HOSTS {
        return Err(ApiError::bad_request(
            "too_many_hosts",
            format!("At most {MAX_ALLOWED_HOSTS} allowed hosts per secret"),
        ));
    }
    let mut out = Vec::new();
    for entry in raw {
        let host = entry.trim().to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        if !valid_host_pattern(&host) {
            return Err(ApiError::bad_request(
                "bad_host_pattern",
                format!("Invalid allowed host pattern {entry:?}"),
            ));
        }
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

/// Validates a Playpen-compatible `HostPattern` (`host`, `*.example.com`, `[::1]:8080`, `host:22`).
/// Rejects bare `*` wildcards for secrets so a project cannot accidentally expose credentials to
/// every host.
fn valid_host_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.len() > 260 || pattern == "*" || pattern.starts_with("*:") {
        return false;
    }
    let (host, port) = if let Some(rest) = pattern.strip_prefix('[') {
        let Some((v6, after)) = rest.split_once(']') else {
            return false;
        };
        if v6.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        let port = match after {
            "" => None,
            r => match r.strip_prefix(':') {
                Some(p) => Some(p),
                None => return false,
            },
        };
        (v6, port)
    } else if let Some((h, p)) = pattern.split_once(':') {
        (h, Some(p))
    } else {
        (pattern, None)
    };
    if let Some(p) = port {
        match p.parse::<u16>() {
            Ok(n) if n > 0 => {}
            _ => return false,
        }
    }
    let dns = host.strip_prefix("*.").unwrap_or(host);
    if dns.parse::<std::net::IpAddr>().is_ok() {
        return !host.starts_with("*.");
    }
    !dns.is_empty()
        && dns.len() <= 253
        && dns.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_')
                })
        })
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
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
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
        .filter(project_secret::Column::ProjectId.eq(project_id))
        .filter(project_secret::Column::Name.eq(name))
        .exec(&state.db)
        .await?;
    Ok(res.rows_affected > 0)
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

/// Records secret usage (from Playpen's `CredentialEvent`s / `credential_hits` or SSH agent logs)
/// and updates `last_used_at` on the secret row.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_audit_event(
    state: &AppState,
    project_id: &ProjectId,
    secret_id: Option<&ProjectSecretId>,
    secret_name: &str,
    job_id: Option<i64>,
    host: &str,
    port: u16,
    action: &str,
    hit_count: u64,
) -> anyhow::Result<()> {
    let now = Utc::now();
    secret_audit_event::ActiveModel {
        id: Set(SecretAuditId::new()),
        project_id: Set(project_id.clone()),
        secret_id: Set(secret_id.cloned()),
        secret_name: Set(secret_name.to_owned()),
        job_id: Set(job_id),
        host: Set(host.to_owned()),
        port: Set(i32::from(port)),
        action: Set(action.to_owned()),
        hit_count: Set(i64::try_from(hit_count).unwrap_or(i64::MAX)),
        created_at: Set(now),
    }
    .insert(&state.db)
    .await?;
    if let Some(id) = secret_id
        && let Some(row) = project_secret::Entity::find_by_id(id.clone())
            .one(&state.db)
            .await?
    {
        let mut active = row.into_active_model();
        active.last_used_at = Set(Some(now));
        active.update(&state.db).await?;
    }
    Ok(())
}

/// One decrypted HTTP header credential rule for a source fetch VM.
#[derive(Clone)]
pub(crate) struct ProjectFetchRule {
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

/// Loads `HttpHeader` secrets marked [`SecretAvailability::SourceFetch`] for `project_id`,
/// producing host-side proxy rules and a deterministic version-bound `cache_scope` so credentialed
/// source bundles are strictly isolated per project and invalidated on secret rotation/deletion.
pub(crate) async fn fetch_credentials_for_project(
    state: &AppState,
    project_id: &ProjectId,
) -> anyhow::Result<Option<ProjectFetchCredentials>> {
    use sha2::Digest as _;
    let rows = project_secret::Entity::find()
        .filter(project_secret::Column::ProjectId.eq(project_id.clone()))
        .filter(project_secret::Column::Kind.eq(ProjectSecretKind::HttpHeader))
        .filter(project_secret::Column::Availability.eq(SecretAvailability::SourceFetch))
        .order_by_asc(project_secret::Column::Name)
        .all(&state.db)
        .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut version_hash = sha2::Sha256::new();
    version_hash.update(project_id.as_str().as_bytes());
    version_hash.update(b"\0");
    let mut rules = Vec::new();
    for row in rows {
        let plain_bytes = state.secrets.decrypt(project_id, &row.ciphertext)?;
        let value = String::from_utf8(plain_bytes).context("decrypted secret is not UTF-8")?;
        let allowed_hosts: Vec<String> =
            serde_json::from_value(row.allowed_hosts).unwrap_or_default();
        let header = row
            .header_name
            .unwrap_or_else(|| "authorization".to_owned());
        version_hash.update(row.id.as_str().as_bytes());
        version_hash.update(b":");
        version_hash.update(row.version.to_be_bytes());
        version_hash.update(b":");
        version_hash.update(header.as_bytes());
        version_hash.update(b"\0");
        for host in allowed_hosts {
            version_hash.update(host.as_bytes());
            version_hash.update(b"\0");
            rules.push(ProjectFetchRule {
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
    let digest = version_hash.finalize();
    let hex_digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Ok(Some(ProjectFetchCredentials {
        cache_scope: format!("{}:{hex_digest}", project_id.as_str()),
        rules,
    }))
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
        let allowed_hosts: Vec<String> =
            serde_json::from_value(row.allowed_hosts).unwrap_or_default();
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
            &f.state,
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
