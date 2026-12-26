//! Per-project SSH certificate authority, deploy settings, and host-side ephemeral SSH agent
//! (`agent-docs/nix-forge-plan.md` §2).
//!
//! Each project has its own ed25519 CA key stored encrypted in `project_ssh_ca_keys` (AES-256-GCM
//! via [`crate::server::secrets::SecretVault`] with `project_id` as AAD). Effect jobs never
//! receive private deploy keys inside the VM: the host (server or trusted remote runner) generates
//! an ephemeral ed25519 keypair in memory, requests one short-lived OpenSSH user certificate bound
//! to the job's timeout, and exposes it over a read-only host-side SSH agent bridged into the
//! guest via Playpen's dedicated 4th vsock port (`SSH_AGENT_PORT`).

use std::fmt;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, ensure};
use chrono::{DateTime, Utc};
use ed25519_dalek::{Signer as _, SigningKey};
use parking_lot::Mutex;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, DatabaseConnection, EntityTrait as _,
    IntoActiveModel as _, QueryFilter as _, QueryOrder as _, Set, SqliteTransactionMode,
    TransactionOptions, TransactionTrait as _,
};
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use ssh_key::certificate::{Builder as CertBuilder, CertType};
use ssh_key::private::Ed25519Keypair;
use ssh_key::{HashAlg, PrivateKey, PublicKey};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::AbortHandle;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::entities::{project, project_deploy_setting, project_ssh_ca_key, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::can_maintain;
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, ProjectSecretId};

const DEFAULT_EFFECT_TIMEOUT_SECS: i32 = 600;
const MIN_EFFECT_TIMEOUT_SECS: i32 = 60;
const MAX_EFFECT_TIMEOUT_SECS: i32 = 3600;
const MAX_DEPLOY_BOOKMARKS: usize = 16;
const MAX_SSH_PRINCIPALS: usize = 16;
const MAX_DEPLOY_HOSTS: usize = 32;
const MAX_KNOWN_HOSTS_BYTES: usize = 64 << 10;

/// Maximum SSH agent wire message payload (256 KiB).
const MAX_AGENT_MSG_LEN: usize = 256 << 10;

// OpenSSH agent protocol message types (`PROTOCOL.agent`).
const SSH_AGENT_FAILURE: u8 = 5;
const SSH_AGENTC_REQUEST_IDENTITIES: u8 = 11;
const SSH_AGENT_IDENTITIES_ANSWER: u8 = 12;
const SSH_AGENTC_SIGN_REQUEST: u8 = 13;
const SSH_AGENT_SIGN_RESPONSE: u8 = 14;

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSshCaKeySummary {
    pub fingerprint: String,
    pub public_key: String,
    pub active: bool,
    pub created_at: DateTime<Utc>,
    pub retired_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectSshCaView {
    pub active_public_key: String,
    pub active_fingerprint: String,
    pub trusted_user_ca_keys_line: String,
    pub nixos_snippet: String,
    pub keys: Vec<ProjectSshCaKeySummary>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeployHostEntry {
    pub host: String,
    pub allow_private: bool,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectDeploySettingsView {
    pub deploy_bookmarks: Vec<String>,
    pub ssh_principals: Vec<String>,
    pub known_hosts: String,
    pub allowed_deploy_hosts: Vec<DeployHostEntry>,
    pub effect_timeout_secs: i32,
    pub dry_run_ssh_enabled: bool,
    pub dry_run_ssh_principals: Vec<String>,
    pub can_allow_private: bool,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct UpdateProjectDeploySettings {
    pub deploy_bookmarks: Vec<String>,
    pub ssh_principals: Vec<String>,
    pub known_hosts: String,
    pub allowed_deploy_hosts: Vec<DeployHostEntry>,
    pub effect_timeout_secs: Option<i32>,
    pub dry_run_ssh_enabled: Option<bool>,
    pub dry_run_ssh_principals: Option<Vec<String>>,
}

/// Signed OpenSSH user certificate returned to an effect host.
#[derive(Clone, Debug)]
pub struct SignedEffectCert {
    pub certificate_openssh: String,
    pub certificate_blob: Vec<u8>,
    pub key_id: String,
    pub ca_fingerprint: String,
    pub valid_after: u64,
    pub valid_before: u64,
}

/// Audit record emitted by [`EphemeralSshAgent`] for each `SSH_AGENTC_SIGN_REQUEST`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshSignEvent {
    pub timestamp: DateTime<Utc>,
    pub key_id: String,
    pub secret_id: Option<ProjectSecretId>,
    pub data_sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredDeployHost {
    host: String,
    #[serde(default)]
    allow_private: bool,
}

/// Effective deploy settings for a project (with defaults applied when no row exists yet).
#[derive(Clone, Debug)]
pub(crate) struct EffectiveDeploySettings {
    pub deploy_bookmarks: Vec<String>,
    pub ssh_principals: Vec<String>,
    pub known_hosts: String,
    pub allowed_deploy_hosts: Vec<DeployHostEntry>,
    pub effect_timeout_secs: i32,
    pub dry_run_ssh_enabled: bool,
    pub dry_run_ssh_principals: Vec<String>,
}

fn generate_ed25519_seed() -> anyhow::Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).context("generate random ed25519 seed")?;
    Ok(seed)
}

fn private_key_from_seed(seed: [u8; 32]) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&seed))
}

fn nixos_ca_snippet(project_path: &str, public_key: &str) -> String {
    format!(
        "# Add to your target host's NixOS configuration (or use shelter.nixosModules.shelter-ssh-ca)\n\
         services.openssh.extraConfig = ''\n\
           TrustedUserCAKeys /etc/ssh/shelter-{slug}-ca.pub\n\
         '';\n\
         environment.etc.\"ssh/shelter-{slug}-ca.pub\".text = ''\n\
           {public_key}\n\
         '';",
        slug = project_path.replace('/', "-"),
    )
}

/// Returns the active CA key row and decrypted 32-byte seed for `project_id`, generating one
/// lazily if the project does not have an active CA key yet.
pub(crate) async fn ensure_active_ca_key(
    state: &AppState,
    project_id: &ProjectId,
) -> anyhow::Result<(project_ssh_ca_key::Model, [u8; 32])> {
    if let Some(existing) = project_ssh_ca_key::Entity::find()
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project_id.clone()))
        .filter(project_ssh_ca_key::Column::RetiredAt.is_null())
        .filter(project_ssh_ca_key::Column::RevokedAt.is_null())
        .order_by_desc(project_ssh_ca_key::Column::CreatedAt)
        .one(&state.db)
        .await?
    {
        let raw = state
            .secrets
            .decrypt(project_id, &existing.ciphertext)
            .context("decrypt project SSH CA key")?;
        let seed: [u8; 32] = raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("stored project SSH CA key has invalid length"))?;
        return Ok((existing, seed));
    }

    let seed = generate_ed25519_seed()?;
    let priv_key = private_key_from_seed(seed);
    let fingerprint = priv_key.fingerprint(HashAlg::Sha256).to_string();
    let public_key = priv_key
        .public_key()
        .to_openssh()
        .context("encode project SSH CA public key")?
        .trim()
        .to_owned();
    let ciphertext = state
        .secrets
        .encrypt(project_id, &seed)
        .context("encrypt project SSH CA key")?;
    let now = Utc::now();

    let txn = state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await?;

    // Re-check inside immediate transaction to avoid racing two concurrent first reads.
    if let Some(existing) = project_ssh_ca_key::Entity::find()
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project_id.clone()))
        .filter(project_ssh_ca_key::Column::RetiredAt.is_null())
        .filter(project_ssh_ca_key::Column::RevokedAt.is_null())
        .order_by_desc(project_ssh_ca_key::Column::CreatedAt)
        .one(&txn)
        .await?
    {
        txn.commit().await?;
        let raw = state
            .secrets
            .decrypt(project_id, &existing.ciphertext)
            .context("decrypt project SSH CA key")?;
        let seed: [u8; 32] = raw
            .try_into()
            .map_err(|_| anyhow::anyhow!("stored project SSH CA key has invalid length"))?;
        return Ok((existing, seed));
    }

    let model = project_ssh_ca_key::ActiveModel {
        fingerprint: Set(fingerprint),
        project_id: Set(project_id.clone()),
        public_key: Set(public_key),
        ciphertext: Set(ciphertext),
        created_at: Set(now),
        retired_at: Set(None),
        revoked_at: Set(None),
    }
    .insert(&txn)
    .await?;
    txn.commit().await?;
    Ok((model, seed))
}

/// Rotates a project's SSH CA key: creates a fresh ed25519 CA key and retires (and optionally
/// revokes) previous active keys.
pub(crate) async fn rotate_ca_key_inner(
    state: &AppState,
    project_id: &ProjectId,
    revoke_previous: bool,
) -> anyhow::Result<project_ssh_ca_key::Model> {
    let seed = generate_ed25519_seed()?;
    let priv_key = private_key_from_seed(seed);
    let fingerprint = priv_key.fingerprint(HashAlg::Sha256).to_string();
    let public_key = priv_key
        .public_key()
        .to_openssh()
        .context("encode project SSH CA public key")?
        .trim()
        .to_owned();
    let ciphertext = state
        .secrets
        .encrypt(project_id, &seed)
        .context("encrypt project SSH CA key")?;
    let now = Utc::now();

    let txn = state
        .db
        .begin_with_options(TransactionOptions {
            sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
            ..Default::default()
        })
        .await?;

    let existing = project_ssh_ca_key::Entity::find()
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project_id.clone()))
        .filter(project_ssh_ca_key::Column::RetiredAt.is_null())
        .all(&txn)
        .await?;
    for row in existing {
        let mut active = row.into_active_model();
        active.retired_at = Set(Some(now));
        if revoke_previous {
            active.revoked_at = Set(Some(now));
        }
        active.update(&txn).await?;
    }

    let inserted = project_ssh_ca_key::ActiveModel {
        fingerprint: Set(fingerprint),
        project_id: Set(project_id.clone()),
        public_key: Set(public_key),
        ciphertext: Set(ciphertext),
        created_at: Set(now),
        retired_at: Set(None),
        revoked_at: Set(None),
    }
    .insert(&txn)
    .await?;
    txn.commit().await?;
    Ok(inserted)
}

/// Signs an OpenSSH user certificate for an ephemeral public key using the project's active SSH CA
/// key. Omits `force-command` so `deploy-rs` / `nix-copy-closure` can execute, and omits all
/// forwarding extensions (`permit-agent-forwarding`, `permit-port-forwarding`, `permit-X11-forwarding`).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn sign_effect_user_cert(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &str,
    job_id: i64,
    commit_id: &str,
    ephemeral_pubkey_openssh: &str,
    principals: &[String],
    valid_secs: u64,
) -> anyhow::Result<SignedEffectCert> {
    ensure!(
        !principals.is_empty(),
        "project has no SSH principals configured for deploy certificates"
    );
    let (ca_row, ca_seed) = ensure_active_ca_key(state, project_id).await?;
    let ca_key = private_key_from_seed(ca_seed);

    let subject_pubkey = PublicKey::from_openssh(ephemeral_pubkey_openssh.trim())
        .context("parse ephemeral SSH public key")?;
    ensure!(
        subject_pubkey.algorithm().is_ed25519(),
        "ephemeral deploy SSH key must be ssh-ed25519"
    );

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock before unix epoch")?
        .as_secs();
    // Allow 30 seconds of clock skew before `now`, and bound validity tightly to the job timeout.
    let valid_after = now_secs.saturating_sub(30);
    let clamped_valid_secs = valid_secs.clamp(60, 7200);
    let valid_before = now_secs.saturating_add(clamped_valid_secs);

    let mut nonce = [0u8; 32];
    getrandom::fill(&mut nonce).context("generate SSH certificate nonce")?;

    let short_commit = &commit_id[..commit_id.len().min(12)];
    let key_id = format!("shelter:{project_path}:job-{job_id}:{short_commit}");

    let mut builder = CertBuilder::new(&nonce, subject_pubkey, valid_after, valid_before)
        .context("initialize OpenSSH certificate builder")?;
    builder
        .serial(u64::try_from(job_id.max(0)).unwrap_or(0))
        .context("set certificate serial")?;
    builder.key_id(&key_id).context("set certificate key_id")?;
    builder
        .cert_type(CertType::User)
        .context("set certificate type")?;
    for principal in principals {
        builder
            .valid_principal(principal)
            .with_context(|| format!("add valid principal {principal:?}"))?;
    }

    let cert = builder
        .sign(&ca_key)
        .context("sign OpenSSH user certificate with project CA")?;
    let certificate_openssh = cert
        .to_openssh()
        .context("encode OpenSSH user certificate")?;
    let certificate_blob = cert
        .to_bytes()
        .context("encode OpenSSH user certificate wire blob")?;

    Ok(SignedEffectCert {
        certificate_openssh,
        certificate_blob,
        key_id,
        ca_fingerprint: ca_row.fingerprint,
        valid_after,
        valid_before,
    })
}

pub(crate) async fn effective_deploy_settings(
    db: &DatabaseConnection,
    project: &project::Model,
) -> ApiResult<EffectiveDeploySettings> {
    let row = project_deploy_setting::Entity::find_by_id(project.id.clone())
        .one(db)
        .await?;
    let default_bookmark = project.default_bookmark.clone();
    let Some(row) = row else {
        return Ok(EffectiveDeploySettings {
            deploy_bookmarks: vec![default_bookmark],
            ssh_principals: Vec::new(),
            known_hosts: String::new(),
            allowed_deploy_hosts: Vec::new(),
            effect_timeout_secs: DEFAULT_EFFECT_TIMEOUT_SECS,
            dry_run_ssh_enabled: false,
            dry_run_ssh_principals: Vec::new(),
        });
    };
    let mut deploy_bookmarks: Vec<String> =
        serde_json::from_value(row.deploy_bookmarks).unwrap_or_default();
    if deploy_bookmarks.is_empty() {
        deploy_bookmarks.push(default_bookmark);
    }
    let ssh_principals: Vec<String> =
        serde_json::from_value(row.ssh_principals).unwrap_or_default();
    let stored_hosts: Vec<StoredDeployHost> =
        serde_json::from_value(row.allowed_deploy_hosts).unwrap_or_default();
    let allowed_deploy_hosts = stored_hosts
        .into_iter()
        .map(|h| DeployHostEntry {
            host: h.host,
            allow_private: h.allow_private,
        })
        .collect();
    let dry_run_ssh_principals: Vec<String> =
        serde_json::from_value(row.dry_run_ssh_principals).unwrap_or_default();
    Ok(EffectiveDeploySettings {
        deploy_bookmarks,
        ssh_principals,
        known_hosts: row.known_hosts,
        allowed_deploy_hosts,
        effect_timeout_secs: row
            .effect_timeout_secs
            .clamp(MIN_EFFECT_TIMEOUT_SECS, MAX_EFFECT_TIMEOUT_SECS),
        dry_run_ssh_enabled: row.dry_run_ssh_enabled,
        dry_run_ssh_principals,
    })
}

fn valid_principal(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 64
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'@'))
}

fn valid_bookmark_name(b: &str) -> bool {
    !b.is_empty()
        && b.len() <= 128
        && !b.chars().any(|c| c.is_whitespace() || c.is_control())
        && !b.contains("..")
}

fn valid_deploy_host(pattern: &str) -> bool {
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
    } else if let Some((h, p)) = pattern.rsplit_once(':') {
        if h.contains(':') {
            return false;
        }
        (h, Some(p))
    } else {
        (pattern, None)
    };
    if let Some(p) = port {
        let Ok(n) = p.parse::<u16>() else {
            return false;
        };
        if n == 0 {
            return false;
        }
    }
    let host = host.strip_prefix("*.").unwrap_or(host);
    if host.is_empty() || host.contains('*') || host.starts_with('.') || host.ends_with('.') {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

async fn resolve_maintainer_project(
    state: &AppState,
    viewer: &user::Model,
    raw_path: &str,
) -> ApiResult<project::Model> {
    let project_path = ProjectPath::parse(raw_path)
        .ok_or_else(|| ApiError::bad_request("bad_path", "Invalid project path"))?;
    let project = access::readable(&state.db, &viewer.id, project_path.as_str()).await?;
    if !can_maintain(&state.db, &project.id, viewer)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::forbidden(
            "Only project maintainers can manage SSH CA and deploy settings",
        ));
    }
    Ok(project)
}

async fn build_ca_view(state: &AppState, project: &project::Model) -> ApiResult<ProjectSshCaView> {
    let (active, _) = ensure_active_ca_key(state, &project.id)
        .await
        .map_err(ApiError::internal)?;
    let rows = project_ssh_ca_key::Entity::find()
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project.id.clone()))
        .order_by_desc(project_ssh_ca_key::Column::CreatedAt)
        .all(&state.db)
        .await?;
    let keys = rows
        .into_iter()
        .map(|r| ProjectSshCaKeySummary {
            active: r.retired_at.is_none() && r.revoked_at.is_none(),
            fingerprint: r.fingerprint,
            public_key: r.public_key,
            created_at: r.created_at,
            retired_at: r.retired_at,
            revoked_at: r.revoked_at,
        })
        .collect();
    let nixos_snippet = nixos_ca_snippet(&project.path, &active.public_key);
    Ok(ProjectSshCaView {
        trusted_user_ca_keys_line: active.public_key.clone(),
        active_public_key: active.public_key,
        active_fingerprint: active.fingerprint,
        nixos_snippet,
        keys,
    })
}

/// Reads the project's SSH CA public key and key history (lazily generating the CA key on first
/// access). Maintainers only.
#[treat::rpc(browser)]
pub async fn project_ssh_ca(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectSshCaView> {
    let project = resolve_maintainer_project(state, viewer.user(), &path).await?;
    build_ca_view(state, &project).await
}

/// Rotates the project's SSH CA key (maintainers only).
#[treat::rpc(browser)]
pub async fn rotate_project_ssh_ca(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    revoke_previous: Option<bool>,
) -> ApiResult<ProjectSshCaView> {
    let project = resolve_maintainer_project(state, viewer.user(), &path).await?;
    rotate_ca_key_inner(state, &project.id, revoke_previous.unwrap_or(false))
        .await
        .map_err(ApiError::internal)?;
    build_ca_view(state, &project).await
}

/// Revokes a specific project SSH CA key fingerprint (maintainers only). If it was active, a fresh
/// replacement key is immediately generated.
#[treat::rpc(browser)]
pub async fn revoke_project_ssh_ca(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    fingerprint: String,
) -> ApiResult<ProjectSshCaView> {
    let project = resolve_maintainer_project(state, viewer.user(), &path).await?;
    let fp = fingerprint.trim().to_owned();
    let row = project_ssh_ca_key::Entity::find_by_id(fp.clone())
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project.id.clone()))
        .one(&state.db)
        .await?
        .ok_or_else(|| ApiError::not_found("ssh_ca_not_found", "SSH CA key not found"))?;
    let now = Utc::now();
    let mut active = row.into_active_model();
    if active.retired_at.as_ref().is_none() {
        active.retired_at = Set(Some(now));
    }
    active.revoked_at = Set(Some(now));
    active.update(&state.db).await?;
    build_ca_view(state, &project).await
}

/// Reads a project's deploy & effect settings (maintainers only).
#[treat::rpc(browser)]
pub async fn project_deploy_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectDeploySettingsView> {
    let project = resolve_maintainer_project(state, viewer.user(), &path).await?;
    let eff = effective_deploy_settings(&state.db, &project).await?;
    Ok(ProjectDeploySettingsView {
        deploy_bookmarks: eff.deploy_bookmarks,
        ssh_principals: eff.ssh_principals,
        known_hosts: eff.known_hosts,
        allowed_deploy_hosts: eff.allowed_deploy_hosts,
        effect_timeout_secs: eff.effect_timeout_secs,
        dry_run_ssh_enabled: eff.dry_run_ssh_enabled,
        dry_run_ssh_principals: eff.dry_run_ssh_principals,
        can_allow_private: viewer.user().is_admin,
    })
}

/// Updates a project's deploy & effect settings (maintainers only; `allow_private` on deploy hosts
/// requires instance admin; changes to `deploy_bookmarks` are recorded in the audit log).
#[treat::rpc(browser)]
pub async fn update_project_deploy_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpdateProjectDeploySettings,
) -> ApiResult<ProjectDeploySettingsView> {
    let project = resolve_maintainer_project(state, viewer.user(), &path).await?;
    let prev = effective_deploy_settings(&state.db, &project).await?;

    let mut deploy_bookmarks = Vec::new();
    for raw in &input.deploy_bookmarks {
        let b = raw.trim();
        if b.is_empty() {
            continue;
        }
        if !valid_bookmark_name(b) {
            return Err(ApiError::bad_request(
                "bad_bookmark",
                format!("Invalid deploy bookmark name {raw:?}"),
            ));
        }
        if !deploy_bookmarks.iter().any(|x| x == b) {
            deploy_bookmarks.push(b.to_owned());
        }
    }
    if deploy_bookmarks.is_empty() {
        deploy_bookmarks.push(project.default_bookmark.clone());
    }
    if deploy_bookmarks.len() > MAX_DEPLOY_BOOKMARKS {
        return Err(ApiError::bad_request(
            "too_many_bookmarks",
            format!("At most {MAX_DEPLOY_BOOKMARKS} deploy bookmarks are allowed"),
        ));
    }

    let validate_principals = |raw: &[String]| -> ApiResult<Vec<String>> {
        let mut out = Vec::new();
        for p in raw {
            let trimmed = p.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !valid_principal(trimmed) {
                return Err(ApiError::bad_request(
                    "bad_principal",
                    format!("Invalid SSH principal {p:?}"),
                ));
            }
            if !out.iter().any(|x| x == trimmed) {
                out.push(trimmed.to_owned());
            }
        }
        if out.len() > MAX_SSH_PRINCIPALS {
            return Err(ApiError::bad_request(
                "too_many_principals",
                format!("At most {MAX_SSH_PRINCIPALS} SSH principals are allowed"),
            ));
        }
        Ok(out)
    };

    let ssh_principals = validate_principals(&input.ssh_principals)?;
    let dry_run_ssh_principals =
        validate_principals(input.dry_run_ssh_principals.as_deref().unwrap_or(&[]))?;

    if input.known_hosts.len() > MAX_KNOWN_HOSTS_BYTES || input.known_hosts.contains('\0') {
        return Err(ApiError::bad_request(
            "bad_known_hosts",
            "known_hosts must be UTF-8 text without NUL bytes and at most 64 KiB",
        ));
    }

    if input.allowed_deploy_hosts.len() > MAX_DEPLOY_HOSTS {
        return Err(ApiError::bad_request(
            "too_many_hosts",
            format!("At most {MAX_DEPLOY_HOSTS} deploy hosts are allowed"),
        ));
    }
    let mut allowed_deploy_hosts: Vec<StoredDeployHost> = Vec::new();
    for entry in &input.allowed_deploy_hosts {
        let host = entry.host.trim().to_ascii_lowercase();
        if host.is_empty() {
            continue;
        }
        if !valid_deploy_host(&host) {
            return Err(ApiError::bad_request(
                "bad_deploy_host",
                format!("Invalid deploy host pattern {:?}", entry.host),
            ));
        }
        let previously_private = prev
            .allowed_deploy_hosts
            .iter()
            .any(|h| h.host == host && h.allow_private);
        if entry.allow_private && !previously_private && !viewer.user().is_admin {
            return Err(ApiError::forbidden(
                "Only server administrators may enable private/LAN/Tailscale deploy hosts",
            ));
        }
        if let Some(existing) = allowed_deploy_hosts.iter_mut().find(|h| h.host == host) {
            existing.allow_private = entry.allow_private;
        } else {
            allowed_deploy_hosts.push(StoredDeployHost {
                host,
                allow_private: entry.allow_private,
            });
        }
    }

    let timeout = input
        .effect_timeout_secs
        .unwrap_or(prev.effect_timeout_secs)
        .clamp(MIN_EFFECT_TIMEOUT_SECS, MAX_EFFECT_TIMEOUT_SECS);
    let dry_run_ssh_enabled = input
        .dry_run_ssh_enabled
        .unwrap_or(prev.dry_run_ssh_enabled);
    let now = Utc::now();

    let model = project_deploy_setting::ActiveModel {
        project_id: Set(project.id.clone()),
        deploy_bookmarks: Set(serde_json::json!(deploy_bookmarks)),
        ssh_principals: Set(serde_json::json!(ssh_principals)),
        known_hosts: Set(input.known_hosts.clone()),
        allowed_deploy_hosts: Set(serde_json::json!(allowed_deploy_hosts)),
        effect_timeout_secs: Set(timeout),
        dry_run_ssh_enabled: Set(dry_run_ssh_enabled),
        dry_run_ssh_principals: Set(serde_json::json!(dry_run_ssh_principals)),
        updated_at: Set(now),
    };

    if project_deploy_setting::Entity::find_by_id(project.id.clone())
        .one(&state.db)
        .await?
        .is_some()
    {
        model.update(&state.db).await?;
    } else {
        model.insert(&state.db).await?;
    }

    // Decision #4: log every deploy-bookmark change into the audit trail.
    if prev.deploy_bookmarks != deploy_bookmarks {
        tracing::info!(
            project = %project.path,
            actor = %viewer.user().username,
            old = ?prev.deploy_bookmarks,
            new = ?deploy_bookmarks,
            "updated project deploy bookmarks"
        );
        let _ = crate::server::secrets::record_audit_event(
            state,
            &project.id,
            None,
            "deploy_bookmarks",
            None,
            &project.path,
            0,
            &format!(
                "update_deploy_bookmarks({}) {} -> {}",
                viewer.user().username,
                prev.deploy_bookmarks.join(","),
                deploy_bookmarks.join(",")
            ),
            1,
        )
        .await;
    }

    let eff = effective_deploy_settings(&state.db, &project).await?;
    Ok(ProjectDeploySettingsView {
        deploy_bookmarks: eff.deploy_bookmarks,
        ssh_principals: eff.ssh_principals,
        known_hosts: eff.known_hosts,
        allowed_deploy_hosts: eff.allowed_deploy_hosts,
        effect_timeout_secs: eff.effect_timeout_secs,
        dry_run_ssh_enabled: eff.dry_run_ssh_enabled,
        dry_run_ssh_principals: eff.dry_run_ssh_principals,
        can_allow_private: viewer.user().is_admin,
    })
}

/// REST helper: returns the project's SSH CA view.
pub(crate) async fn rest_project_ssh_ca(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
) -> ApiResult<ProjectSshCaView> {
    if !can_maintain(&state.db, &project.id, viewer)
        .await
        .map_err(ApiError::internal)?
    {
        return Err(ApiError::forbidden(
            "Only project maintainers can view SSH CA settings",
        ));
    }
    build_ca_view(state, project).await
}

// ---------------------------------------------------------------------------
// Host-side ephemeral SSH agent (OpenSSH `PROTOCOL.agent`)
// ---------------------------------------------------------------------------

struct AgentIdentity {
    /// Wire-encoded public key or OpenSSH certificate blob returned in `IDENTITIES_ANSWER`.
    blob: Vec<u8>,
    comment: String,
    secret_id: Option<ProjectSecretId>,
    signing_key: SigningKey,
}

/// Read-only in-memory OpenSSH agent listening on a host Unix socket (`0600`) for one effect run.
///
/// Never writes private keys to disk and refuses all mutation commands (`ADD_IDENTITY`, etc.).
/// Records every signature operation so Shelter can write accurate secret audit logs.
pub struct EphemeralSshAgent {
    socket_path: PathBuf,
    _dir: tempfile::TempDir,
    task: AbortHandle,
    events: Arc<Mutex<Vec<SshSignEvent>>>,
}

impl fmt::Debug for EphemeralSshAgent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EphemeralSshAgent")
            .field("socket_path", &self.socket_path)
            .finish()
    }
}

impl Drop for EphemeralSshAgent {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Builder for [`EphemeralSshAgent`] that collects ephemeral CA-certified identities and optional
/// fallback `SshKey` project secrets before binding the Unix socket.
#[derive(Default)]
pub struct EphemeralSshAgentBuilder {
    identities: Vec<AgentIdentity>,
}

impl EphemeralSshAgentBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates an ephemeral ed25519 keypair in memory, returns its OpenSSH public key string so
    /// the caller can sign a user certificate (locally or via `POST /api/v1/runner/jobs/{id}/ssh-cert`),
    /// and returns a closure/pair to install the signed cert.
    pub fn generate_ephemeral_ed25519() -> anyhow::Result<(SigningKey, String)> {
        let seed = generate_ed25519_seed()?;
        let signing_key = SigningKey::from_bytes(&seed);
        let priv_key = private_key_from_seed(seed);
        let pub_openssh = priv_key
            .public_key()
            .to_openssh()
            .context("encode ephemeral ed25519 public key")?
            .trim()
            .to_owned();
        Ok((signing_key, pub_openssh))
    }

    /// Adds a CA-signed OpenSSH user certificate paired with its ephemeral ed25519 signing key.
    pub fn add_certified_ed25519(
        &mut self,
        signing_key: SigningKey,
        cert_blob: Vec<u8>,
        key_id: String,
    ) {
        self.identities.push(AgentIdentity {
            blob: cert_blob,
            comment: key_id,
            secret_id: None,
            signing_key,
        });
    }

    /// Adds a fallback raw ed25519 SSH private key from a `ProjectSecretKind::SshKey` secret.
    pub fn add_fallback_ssh_key(
        &mut self,
        secret_id: ProjectSecretId,
        secret_name: String,
        openssh_private_key: &str,
    ) -> anyhow::Result<()> {
        let parsed = PrivateKey::from_openssh(openssh_private_key.trim())
            .with_context(|| format!("parse SSH private key secret {secret_name:?}"))?;
        let ed = parsed
            .key_data()
            .ed25519()
            .ok_or_else(|| anyhow::anyhow!("SSH key secret {secret_name:?} must be ed25519"))?;
        let signing_key = SigningKey::from_bytes(ed.private.as_ref());
        let pub_blob = parsed
            .public_key()
            .to_bytes()
            .context("encode fallback SSH public key blob")?;
        self.identities.push(AgentIdentity {
            blob: pub_blob,
            comment: format!("secret:{secret_name}"),
            secret_id: Some(secret_id),
            signing_key,
        });
        Ok(())
    }

    /// Binds a `0600` Unix socket in a fresh temporary directory and starts serving OpenSSH agent
    /// requests until the returned handle is dropped.
    pub fn start(self) -> anyhow::Result<EphemeralSshAgent> {
        let dir = tempfile::Builder::new()
            .prefix("shelter-ssh-agent-")
            .tempdir()
            .context("create temp dir for ephemeral SSH agent")?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .context("chmod SSH agent dir 0700")?;
        let socket_path = dir.path().join("agent.sock");
        let listener =
            UnixListener::bind(&socket_path).context("bind ephemeral SSH agent Unix socket")?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .context("chmod SSH agent socket 0600")?;

        let identities = Arc::new(self.identities);
        let events: Arc<Mutex<Vec<SshSignEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let events_bg = Arc::clone(&events);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let ids = Arc::clone(&identities);
                let ev = Arc::clone(&events_bg);
                tokio::spawn(async move {
                    let _ = serve_agent_conn(stream, ids, ev).await;
                });
            }
        })
        .abort_handle();

        Ok(EphemeralSshAgent {
            socket_path,
            _dir: dir,
            task,
            events,
        })
    }
}

impl EphemeralSshAgent {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn sign_events(&self) -> Vec<SshSignEvent> {
        self.events.lock().clone()
    }
}

fn push_ssh_string(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn read_ssh_string<'a>(slice: &mut &'a [u8]) -> Option<&'a [u8]> {
    if slice.len() < 4 {
        return None;
    }
    let len = u32::from_be_bytes(slice[..4].try_into().ok()?) as usize;
    *slice = &slice[4..];
    if slice.len() < len {
        return None;
    }
    let out = &slice[..len];
    *slice = &slice[len..];
    Some(out)
}

async fn write_agent_packet(stream: &mut UnixStream, payload: &[u8]) -> std::io::Result<()> {
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(payload).await?;
    stream.flush().await
}

async fn serve_agent_conn(
    mut stream: UnixStream,
    identities: Arc<Vec<AgentIdentity>>,
    events: Arc<Mutex<Vec<SshSignEvent>>>,
) -> std::io::Result<()> {
    loop {
        let mut len_buf = [0u8; 4];
        match stream.read_exact(&mut len_buf).await {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        }
        let msg_len = u32::from_be_bytes(len_buf) as usize;
        if msg_len == 0 || msg_len > MAX_AGENT_MSG_LEN {
            return Ok(());
        }
        let mut msg = vec![0u8; msg_len];
        stream.read_exact(&mut msg).await?;

        let reply = handle_agent_message(&msg, &identities, &events);
        write_agent_packet(&mut stream, &reply).await?;
    }
}

fn handle_agent_message(
    msg: &[u8],
    identities: &[AgentIdentity],
    events: &Mutex<Vec<SshSignEvent>>,
) -> Vec<u8> {
    let Some((&msg_type, mut body)) = msg.split_first() else {
        return vec![SSH_AGENT_FAILURE];
    };
    match msg_type {
        SSH_AGENTC_REQUEST_IDENTITIES => {
            let mut out = Vec::new();
            out.push(SSH_AGENT_IDENTITIES_ANSWER);
            out.extend_from_slice(&(identities.len() as u32).to_be_bytes());
            for id in identities {
                push_ssh_string(&mut out, &id.blob);
                push_ssh_string(&mut out, id.comment.as_bytes());
            }
            out
        }
        SSH_AGENTC_SIGN_REQUEST => {
            let Some(key_blob) = read_ssh_string(&mut body) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let Some(data) = read_ssh_string(&mut body) else {
                return vec![SSH_AGENT_FAILURE];
            };
            // Trailing flags u32 (ignored for ed25519).
            let Some(identity) = identities.iter().find(|id| id.blob == key_blob) else {
                return vec![SSH_AGENT_FAILURE];
            };
            let sig = identity.signing_key.sign(data);
            let mut sig_blob = Vec::with_capacity(4 + 11 + 4 + 64);
            push_ssh_string(&mut sig_blob, b"ssh-ed25519");
            push_ssh_string(&mut sig_blob, &sig.to_bytes());

            events.lock().push(SshSignEvent {
                timestamp: Utc::now(),
                key_id: identity.comment.clone(),
                secret_id: identity.secret_id.clone(),
                data_sha256: hex::encode(sha2::Sha256::digest(data)),
            });

            let mut out = Vec::with_capacity(1 + 4 + sig_blob.len());
            out.push(SSH_AGENT_SIGN_RESPONSE);
            push_ssh_string(&mut out, &sig_blob);
            out
        }
        _ => vec![SSH_AGENT_FAILURE],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use ed25519_dalek::{Signature, Verifier as _};
    use ssh_key::Certificate;

    async fn roundtrip_agent(stream: &mut UnixStream, req: &[u8]) -> Vec<u8> {
        write_agent_packet(stream, req).await.unwrap();
        let mut len_buf = [0u8; 4];
        stream.read_exact(&mut len_buf).await.unwrap();
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut buf = vec![0u8; len];
        stream.read_exact(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn project_ssh_ca_signs_user_cert_and_ephemeral_agent_signs_challenges() {
        let f = ProjectFixture::new("alice/deploy").await;
        let project = f.project().await;
        let project_id = rows::project_id(&project);

        let (ca_row, _) = ensure_active_ca_key(&f.state, &project_id).await.unwrap();
        let ca_pub = PublicKey::from_openssh(&ca_row.public_key).unwrap();

        let (signing_key, pub_openssh) =
            EphemeralSshAgentBuilder::generate_ephemeral_ed25519().unwrap();
        let signed = sign_effect_user_cert(
            &f.state,
            &project_id,
            "alice/deploy",
            42,
            "0123456789abcdef0123456789abcdef01234567",
            &pub_openssh,
            &["deploy".into(), "root".into()],
            660,
        )
        .await
        .unwrap();

        // Certificate parses, carries the expected principals and key_id, has no force-command,
        // and verifies against the project's CA public key.
        let cert = Certificate::from_openssh(&signed.certificate_openssh).unwrap();
        assert_eq!(cert.cert_type(), CertType::User);
        assert_eq!(cert.key_id(), "shelter:alice/deploy:job-42:0123456789ab");
        assert_eq!(cert.valid_principals(), &["deploy", "root"]);
        assert!(cert.critical_options().get("force-command").is_none());
        assert_eq!(
            cert.signature_key().fingerprint(HashAlg::Sha256),
            ca_pub.fingerprint(HashAlg::Sha256)
        );
        cert.verify_signature().unwrap();

        // Start ephemeral host agent and exercise OpenSSH agent protocol over its Unix socket.
        let mut builder = EphemeralSshAgentBuilder::new();
        let verifying_key = signing_key.verifying_key();
        builder.add_certified_ed25519(signing_key, signed.certificate_blob.clone(), signed.key_id);
        let agent = builder.start().unwrap();

        let mut client = UnixStream::connect(agent.socket_path()).await.unwrap();

        // 1. REQUEST_IDENTITIES returns our cert blob + comment.
        let id_resp = roundtrip_agent(&mut client, &[SSH_AGENTC_REQUEST_IDENTITIES]).await;
        assert_eq!(id_resp[0], SSH_AGENT_IDENTITIES_ANSWER);
        let count = u32::from_be_bytes(id_resp[1..5].try_into().unwrap());
        assert_eq!(count, 1);
        let mut rest = &id_resp[5..];
        let returned_blob = read_ssh_string(&mut rest).unwrap();
        let returned_comment = std::str::from_utf8(read_ssh_string(&mut rest).unwrap()).unwrap();
        assert_eq!(returned_blob, signed.certificate_blob.as_slice());
        assert_eq!(returned_comment, "shelter:alice/deploy:job-42:0123456789ab");

        // 2. SIGN_REQUEST produces a valid ed25519 SSH signature and records an audit event.
        let challenge = b"ssh-userauth-session-challenge-bytes";
        let mut sign_req = vec![SSH_AGENTC_SIGN_REQUEST];
        push_ssh_string(&mut sign_req, returned_blob);
        push_ssh_string(&mut sign_req, challenge);
        sign_req.extend_from_slice(&0u32.to_be_bytes());
        let sign_resp = roundtrip_agent(&mut client, &sign_req).await;
        assert_eq!(sign_resp[0], SSH_AGENT_SIGN_RESPONSE);
        let mut srest = &sign_resp[1..];
        let mut sig_blob = read_ssh_string(&mut srest).unwrap();
        let sig_algo = read_ssh_string(&mut sig_blob).unwrap();
        let sig_bytes = read_ssh_string(&mut sig_blob).unwrap();
        assert_eq!(sig_algo, b"ssh-ed25519");
        let sig = Signature::from_slice(sig_bytes).unwrap();
        verifying_key.verify(challenge, &sig).unwrap();

        let events = agent.sign_events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].key_id, "shelter:alice/deploy:job-42:0123456789ab");

        // 3. Unknown/mutation opcodes are refused (read-only agent).
        let fail_resp = roundtrip_agent(&mut client, &[17u8]).await; // ADD_IDENTITY
        assert_eq!(fail_resp, vec![SSH_AGENT_FAILURE]);
    }

    #[tokio::test]
    async fn rotate_and_revoke_project_ssh_ca_tracks_history() {
        let f = ProjectFixture::new("alice/ca-rot").await;
        let project = f.project().await;
        let project_id = rows::project_id(&project);

        let (first, _) = ensure_active_ca_key(&f.state, &project_id).await.unwrap();
        let second = rotate_ca_key_inner(&f.state, &project_id, false)
            .await
            .unwrap();
        assert_ne!(first.fingerprint, second.fingerprint);

        let rows = project_ssh_ca_key::Entity::find()
            .filter(project_ssh_ca_key::Column::ProjectId.eq(project_id.clone()))
            .all(&f.state.db)
            .await
            .unwrap();
        assert_eq!(rows.len(), 2);
        let old = rows
            .iter()
            .find(|r| r.fingerprint == first.fingerprint)
            .unwrap();
        assert!(old.retired_at.is_some());
        assert!(old.revoked_at.is_none());
        let cur = rows
            .iter()
            .find(|r| r.fingerprint == second.fingerprint)
            .unwrap();
        assert!(cur.retired_at.is_none());
    }
}
