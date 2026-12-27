//! Per-project SSH certificate authority and deploy settings (`agent-docs/nix-forge-plan.md` §2).
//!
//! Each project has its own ed25519 CA key, stored encrypted in `project_ssh_ca_keys` (AES-256-GCM via
//! [`crate::server::secrets::SecretVault`] with `project_id` as AAD). The host that runs an effect makes
//! a key in memory and gets one short-lived OpenSSH user certificate for it; `shelter-effects` offers
//! that to the VM through an SSH agent on the host.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, ensure};
use chrono::{DateTime, Utc};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::{
    ActiveModelTrait as _, ColumnTrait as _, ConnectionTrait, DatabaseConnection, DbErr,
    EntityTrait as _, IntoActiveModel as _, QueryFilter as _, QueryOrder as _, Set,
    SqliteTransactionMode, TransactionOptions, TransactionTrait as _,
};
use serde::{Deserialize, Serialize};
use shelter_effects::meta::{MAX_TIMEOUT_SECS, MIN_TIMEOUT_SECS};
use shelter_proto::host_pattern::canonical_host_pattern;
use shelter_proto::http::error_code;
use ssh_key::certificate::{Builder as CertBuilder, CertType};
use ssh_key::private::Ed25519Keypair;
use ssh_key::{HashAlg, PrivateKey, PublicKey};
use treat::extract::Extract;

use shelter_proto::refs::is_reserved_bookmark_name;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::compare;
use crate::server::entities::{project, project_deploy_setting, project_ssh_ca_key, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects::{self, can_maintain};
use crate::server::query::statement;
use crate::server::release_pins;
use crate::server::repo::snapshot::CommitInfo;
use crate::server::settings::changed;
use crate::server::storage::ProjectPath;
use crate::server::typeid::ProjectId;

const DEFAULT_EFFECT_TIMEOUT_SECS: i32 = 600;
const MAX_DEPLOY_BOOKMARKS: usize = 16;
const MAX_SSH_PRINCIPALS: usize = 16;
const MAX_DEPLOY_HOSTS: usize = 32;
const MAX_KNOWN_HOSTS_BYTES: usize = 64 << 10;

/// How many commits outside trunk's history a bookmark may have when it starts to deploy.
const MAX_NEW_COMMITS: usize = 10_000;
/// Of how many of them, the newest, the check says whether a proposal put them there.
const MAX_LISTED_COMMITS: usize = 50;
/// How many commits a refusal names.
const MAX_NAMED_COMMITS: usize = 5;

/// How often a save starts again because the project changed meanwhile.
const MAX_SAVE_ATTEMPTS: usize = 5;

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

/// The form of the deploy settings. It saves what differs from `opened` ([`changed`]).
#[treat::schema]
#[derive(Clone, Debug)]
pub struct UpdateProjectDeploySettings {
    /// The settings that the form was opened with.
    pub opened: ProjectDeploySettingsView,
    pub deploy_bookmarks: Vec<String>,
    pub ssh_principals: Vec<String>,
    pub known_hosts: String,
    pub allowed_deploy_hosts: Vec<DeployHostEntry>,
    pub effect_timeout_secs: i32,
    pub dry_run_ssh_enabled: bool,
    pub dry_run_ssh_principals: Vec<String>,
    /// A project admin adds deploy bookmarks although they have commits that no merged proposal
    /// put there (`409 confirm_unreviewed` without it, `confirm-unreviewed` for the page).
    pub accept_unreviewed: bool,
}

/// Signed OpenSSH user certificate returned to an effect host.
#[derive(Clone, Debug)]
pub struct SignedEffectCert {
    pub certificate_openssh: String,
    pub key_id: String,
    pub ca_fingerprint: String,
    pub valid_after: u64,
    pub valid_before: u64,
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

impl EffectiveDeploySettings {
    fn view(self, viewer: &user::Model) -> ProjectDeploySettingsView {
        ProjectDeploySettingsView {
            deploy_bookmarks: self.deploy_bookmarks,
            ssh_principals: self.ssh_principals,
            known_hosts: self.known_hosts,
            allowed_deploy_hosts: self.allowed_deploy_hosts,
            effect_timeout_secs: self.effect_timeout_secs,
            dry_run_ssh_enabled: self.dry_run_ssh_enabled,
            dry_run_ssh_principals: self.dry_run_ssh_principals,
            can_allow_private: viewer.is_admin,
        }
    }
}

fn generate_ed25519_seed() -> anyhow::Result<[u8; 32]> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).context("generate random ed25519 seed")?;
    Ok(seed)
}

fn private_key_from_seed(seed: [u8; 32]) -> PrivateKey {
    PrivateKey::from(Ed25519Keypair::from_seed(&seed))
}

/// What a host that trusts `public_key` adds to its flake's NixOS configuration, with the module of
/// `nix/ssh-ca-module.nix`.
pub(crate) fn nixos_ca_snippet(public_key: &str, principals: &[String]) -> String {
    let principals = if principals.is_empty() {
        "\"deploy\"".to_owned()
    } else {
        // Principals have no characters that a Nix string would need escaped.
        principals
            .iter()
            .map(|name| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "imports = [ inputs.shelter.nixosModules.shelter-ssh-ca ];
services.shelter.sshCa = {{
  enable = true;
  caPublicKeys = [ \"{public_key}\" ];
  # The users that Shelter's deployments may log in as.
  authorizedPrincipals.root = [ {principals} ];
}};"
    )
}

/// [`nixos_ca_snippet`] of the project's active CA key, or `None` when it has no CA yet.
pub(crate) async fn project_ca_snippet(
    db: &DatabaseConnection,
    project: &project::Model,
) -> ApiResult<Option<String>> {
    let Some(key) = active_ca_key(db, &project.id).await? else {
        return Ok(None);
    };
    let settings = effective_deploy_settings(db, project).await?;
    Ok(Some(nixos_ca_snippet(
        &key.public_key,
        &settings.ssh_principals,
    )))
}

async fn active_ca_key(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> Result<Option<project_ssh_ca_key::Model>, DbErr> {
    project_ssh_ca_key::Entity::find()
        .filter(project_ssh_ca_key::Column::ProjectId.eq(project.clone()))
        .filter(project_ssh_ca_key::Column::RetiredAt.is_null())
        .filter(project_ssh_ca_key::Column::RevokedAt.is_null())
        .order_by_desc(project_ssh_ca_key::Column::CreatedAt)
        .one(db)
        .await
}

/// Returns the active CA key row and decrypted 32-byte seed for `project_id`, generating one
/// lazily if the project does not have an active CA key yet.
pub(crate) async fn ensure_active_ca_key(
    state: &AppState,
    project_id: &ProjectId,
) -> anyhow::Result<(project_ssh_ca_key::Model, [u8; 32])> {
    if let Some(existing) = active_ca_key(&state.db, project_id).await? {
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

    Ok(SignedEffectCert {
        certificate_openssh,
        key_id,
        ca_fingerprint: ca_row.fingerprint,
        valid_after,
        valid_before,
    })
}

pub(crate) async fn effective_deploy_settings(
    db: &impl ConnectionTrait,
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
    // Never as an empty list: an effect would run with other settings than the maintainers chose.
    fn read<T: serde::de::DeserializeOwned>(value: serde_json::Value) -> ApiResult<T> {
        serde_json::from_value(value)
            .map_err(|error| ApiError::internal(format!("bad stored deploy settings: {error}")))
    }
    let mut deploy_bookmarks: Vec<String> = read(row.deploy_bookmarks)?;
    if deploy_bookmarks.is_empty() {
        deploy_bookmarks.push(default_bookmark);
    }
    let ssh_principals: Vec<String> = read(row.ssh_principals)?;
    let stored_hosts: Vec<StoredDeployHost> = read(row.allowed_deploy_hosts)?;
    let allowed_deploy_hosts = stored_hosts
        .into_iter()
        .map(|h| DeployHostEntry {
            host: h.host,
            allow_private: h.allow_private,
        })
        .collect();
    let dry_run_ssh_principals: Vec<String> = read(row.dry_run_ssh_principals)?;
    Ok(EffectiveDeploySettings {
        deploy_bookmarks,
        ssh_principals,
        known_hosts: row.known_hosts,
        allowed_deploy_hosts,
        effect_timeout_secs: row
            .effect_timeout_secs
            .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS),
        dry_run_ssh_enabled: row.dry_run_ssh_enabled,
        dry_run_ssh_principals,
    })
}

/// The deploy bookmarks of `project` other than its default one, `trunk`. Only who may push trunk may
/// move them (`push.rs`): their effects get the project's secrets.
pub(crate) async fn extra_deploy_bookmarks(
    db: &impl ConnectionTrait,
    project: &ProjectId,
    trunk: &str,
) -> Result<Vec<String>, DbErr> {
    let row = project_deploy_setting::Entity::find_by_id(project.clone())
        .one(db)
        .await?;
    let Some(row) = row else {
        return Ok(Vec::new());
    };
    let mut bookmarks: Vec<String> = serde_json::from_value(row.deploy_bookmarks)
        .map_err(|error| DbErr::Json(format!("deploy bookmarks of {project}: {error}")))?;
    bookmarks.retain(|name| name != trunk);
    Ok(bookmarks)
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
    let settings = effective_deploy_settings(&state.db, project).await?;
    let nixos_snippet = nixos_ca_snippet(&active.public_key, &settings.ssh_principals);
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
    let settings = effective_deploy_settings(&state.db, &project).await?;
    Ok(settings.view(viewer.user()))
}

/// Updates a project's deploy & effect settings (maintainers only; `allow_private` on deploy hosts
/// requires instance admin; changes to `deploy_bookmarks` are recorded in the audit log). A bookmark
/// that starts to deploy is checked first ([`check_new_bookmarks`]).
#[treat::rpc(browser)]
pub async fn update_project_deploy_settings(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpdateProjectDeploySettings,
) -> ApiResult<ProjectDeploySettingsView> {
    let viewer = viewer.user();
    let project = resolve_maintainer_project(state, viewer, &path).await?;
    let wanted = normalized(&project, &input)?;
    for _ in 0..MAX_SAVE_ATTEMPTS {
        if let Some(settings) =
            save_deploy_settings(state, viewer, &project, &input, &wanted).await?
        {
            return Ok(settings.view(viewer));
        }
    }
    Err(ApiError::conflict(
        "stale_state",
        "The project is being pushed to. Try again.",
    ))
}

/// The settings of `input`, checked and without blanks and duplicates.
fn normalized(
    project: &project::Model,
    input: &UpdateProjectDeploySettings,
) -> ApiResult<EffectiveDeploySettings> {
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
        if is_reserved_bookmark_name(b) {
            return Err(ApiError::bad_request(
                "bad_bookmark",
                format!("{b} is the bookmark of a proposal, so it cannot deploy"),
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
    let mut allowed_deploy_hosts: Vec<DeployHostEntry> = Vec::new();
    for entry in &input.allowed_deploy_hosts {
        let host = entry.host.trim();
        if host.is_empty() {
            continue;
        }
        let host = canonical_host_pattern(host).ok_or_else(|| {
            ApiError::bad_request(
                "bad_deploy_host",
                format!("Invalid deploy host pattern {:?}", entry.host),
            )
        })?;
        if let Some(existing) = allowed_deploy_hosts.iter_mut().find(|h| h.host == host) {
            existing.allow_private = entry.allow_private;
        } else {
            allowed_deploy_hosts.push(DeployHostEntry {
                host,
                allow_private: entry.allow_private,
            });
        }
    }

    Ok(EffectiveDeploySettings {
        deploy_bookmarks,
        ssh_principals: validate_principals(&input.ssh_principals)?,
        known_hosts: input.known_hosts.clone(),
        allowed_deploy_hosts,
        effect_timeout_secs: input
            .effect_timeout_secs
            .clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS),
        dry_run_ssh_enabled: input.dry_run_ssh_enabled,
        dry_run_ssh_principals: validate_principals(&input.dry_run_ssh_principals)?,
    })
}

/// Saves what differs between `wanted` and what the form of `input` was opened with, and gives the
/// settings that the project has then. `None` if the project or its deploy bookmarks changed while
/// this checked the new ones.
async fn save_deploy_settings(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    input: &UpdateProjectDeploySettings,
    wanted: &EffectiveDeploySettings,
) -> ApiResult<Option<EffectiveDeploySettings>> {
    let opened = &input.opened;
    let wanted = wanted.clone();
    let before = effective_deploy_settings(&state.db, project)
        .await?
        .deploy_bookmarks;
    let bookmarks = changed(
        "the deploy bookmarks",
        &opened.deploy_bookmarks,
        wanted.deploy_bookmarks,
        &before,
    )?;
    let added: Vec<&str> = bookmarks
        .iter()
        .flatten()
        .map(String::as_str)
        .filter(|name| *name != project.default_bookmark && !before.iter().any(|b| b == name))
        .collect();
    // The operation that the check looked at.
    let checked = if added.is_empty() {
        None
    } else {
        let accept = input.accept_unreviewed;
        Some(check_new_bookmarks(state, viewer, project, &added, accept).await?)
    };

    let txn = projects::write_txn(state).await?;
    let mut settings = effective_deploy_settings(&txn, project).await?;
    if settings.deploy_bookmarks != before {
        return Ok(None);
    }
    if let Some(seq) = checked {
        let latest = txn
            .query_one_raw(statement(
                "SELECT MAX(seq) FROM shelter_operations WHERE project_id = ?",
                [projects::storage_id(project).as_bytes().to_vec().into()],
            ))
            .await?
            .map(|row| row.try_get_by_index::<Option<i64>>(0))
            .transpose()?
            .flatten();
        if latest != i64::try_from(seq).ok() {
            return Ok(None);
        }
    }
    if let Some(bookmarks) = bookmarks {
        settings.deploy_bookmarks = bookmarks;
    }
    if let Some(hosts) = changed(
        "the deploy hosts",
        &opened.allowed_deploy_hosts,
        wanted.allowed_deploy_hosts,
        &settings.allowed_deploy_hosts,
    )? {
        let newly_private = |host: &DeployHostEntry| {
            host.allow_private && !settings.allowed_deploy_hosts.contains(host)
        };
        if hosts.iter().any(newly_private) && !viewer.is_admin {
            return Err(ApiError::forbidden(
                "Only server administrators may enable private/LAN/Tailscale deploy hosts",
            ));
        }
        settings.allowed_deploy_hosts = hosts;
    }
    macro_rules! change {
        ($($field:ident, $what:literal;)*) => {$(
            if let Some(value) = changed($what, &opened.$field, wanted.$field, &settings.$field)? {
                settings.$field = value;
            }
        )*};
    }
    change! {
        ssh_principals, "the SSH certificate principals";
        known_hosts, "the known_hosts";
        effect_timeout_secs, "the effect timeout";
        dry_run_ssh_enabled, "whether dry runs log in";
        dry_run_ssh_principals, "the principals of dry runs";
    }
    let hosts: Vec<StoredDeployHost> = settings
        .allowed_deploy_hosts
        .iter()
        .map(|entry| StoredDeployHost {
            host: entry.host.clone(),
            allow_private: entry.allow_private,
        })
        .collect();
    let model = project_deploy_setting::ActiveModel {
        project_id: Set(project.id.clone()),
        deploy_bookmarks: Set(serde_json::json!(settings.deploy_bookmarks)),
        ssh_principals: Set(serde_json::json!(settings.ssh_principals)),
        known_hosts: Set(settings.known_hosts.clone()),
        allowed_deploy_hosts: Set(serde_json::json!(hosts)),
        effect_timeout_secs: Set(settings.effect_timeout_secs),
        dry_run_ssh_enabled: Set(settings.dry_run_ssh_enabled),
        dry_run_ssh_principals: Set(serde_json::json!(settings.dry_run_ssh_principals)),
        updated_at: Set(Utc::now()),
    };
    let stored = project_deploy_setting::Entity::find_by_id(project.id.clone())
        .one(&txn)
        .await?;
    if stored.is_some() {
        model.update(&txn).await?;
    } else {
        model.insert(&txn).await?;
    }
    txn.commit().await?;

    // Decision #4: log every deploy-bookmark change into the audit trail.
    if before != settings.deploy_bookmarks {
        tracing::info!(
            project = %project.path,
            actor = %viewer.username,
            old = ?before,
            new = ?settings.deploy_bookmarks,
            unreviewed = input.accept_unreviewed,
            "updated project deploy bookmarks"
        );
        let _ = crate::server::secrets::record_audit_event(
            &state.db,
            &project.id,
            None,
            "deploy_bookmarks",
            None,
            &project.path,
            0,
            &format!(
                "update_deploy_bookmarks({}) {} -> {}{}",
                viewer.username,
                before.join(","),
                settings.deploy_bookmarks.join(","),
                if input.accept_unreviewed {
                    " (accepted unreviewed commits)"
                } else {
                    ""
                }
            ),
            1,
        )
        .await;
    }
    Ok(Some(settings))
}

/// Checks what is already on the bookmarks `added`, which start to deploy: anyone who may read the
/// project may have pushed it. The commits outside trunk's history follow the trunk rules about
/// signatures and conflicts, as a push would have to (`409 unsigned_commits`, `409 trunk_rule`), and
/// merged proposals put them there. Without that, a caller who may push trunk confirms it with
/// `accept` (`409 confirm_unreviewed`), and nobody else adds the bookmark
/// (`409 unreviewed_commits`). It gives the sequence number of the operation that it looked at.
async fn check_new_bookmarks(
    state: &AppState,
    viewer: &user::Model,
    project: &project::Model,
    added: &[&str],
    accept: bool,
) -> ApiResult<u64> {
    let path = projects::storage_path(project).map_err(ApiError::internal)?;
    let rules = projects::merge_rules(&state.db, project).await?;
    let snapshot = state.registry.snapshot(&path).await?;
    let targets = release_pins::bookmarks(&snapshot);
    for name in added {
        // One that doesn't exist yet follows the rules from its first push on.
        let Some(target) = targets.get(*name) else {
            continue;
        };
        let heads: Vec<CommitId> = target.added_ids().cloned().collect();
        // As plain names, these could be refs that point elsewhere.
        let revset = heads
            .iter()
            .map(|id| format!("commit_id({})", id.hex()))
            .collect::<Vec<_>>()
            .join("|");
        let revset = format!("::({revset}) ~ ::trunk()");
        let mut commits = Vec::new();
        loop {
            // A page has fewer rows than asked for, at most.
            let page = snapshot
                .evaluate(&revset, commits.len(), MAX_NEW_COMMITS)
                .await?;
            if page.items.is_empty() {
                break;
            }
            commits.extend(page.items);
            if commits.len() > MAX_NEW_COMMITS {
                return Err(ApiError::conflict(
                    "too_many_commits",
                    format!(
                        "{name} has more than {MAX_NEW_COMMITS} commits that trunk doesn’t have"
                    ),
                ));
            }
        }
        if rules.no_conflicts {
            let conflicted = commits.iter().filter(|commit| commit.conflicted);
            let conflicted = conflicted.map(|commit| &commit.id);
            refuse_new_bookmark(name, error_code::TRUNK_RULE, "conflicted", conflicted)?;
        }
        if rules.changes_signed {
            let all: Vec<&CommitInfo> = commits.iter().collect();
            let signers = compare::signers(state, &snapshot, &all).await?;
            let unsigned = commits.iter().zip(signers);
            let unsigned =
                unsigned.filter_map(|(commit, signer)| signer.is_none().then_some(&commit.id));
            let what = "without a verified signature";
            refuse_new_bookmark(name, error_code::UNSIGNED_COMMITS, what, unsigned)?;
        }
        // The heads tell whether there are any. The newest commits show which.
        let newest = commits
            .iter()
            .take(MAX_LISTED_COMMITS)
            .map(|commit| &commit.id);
        let asked = heads.iter().chain(newest).cloned().collect();
        let unreviewed = release_pins::unreviewed(state, &snapshot, asked).await?;
        if unreviewed.is_empty() {
            continue;
        }
        let may_confirm =
            rules.admin_push && projects::project_admin(&state.db, &project.id, viewer).await?;
        if may_confirm && accept {
            continue;
        }
        let code = if may_confirm {
            "confirm_unreviewed"
        } else {
            "unreviewed_commits"
        };
        // `unreviewed` decides, also when `commits` has none of them.
        let mut listed: Vec<&CommitId> = commits
            .iter()
            .map(|commit| &commit.id)
            .filter(|id| unreviewed.contains(*id))
            .collect();
        if listed.is_empty() {
            listed.extend(&unreviewed);
        }
        refuse_new_bookmark(name, code, "that no merged proposal put there", listed)?;
    }
    Ok(snapshot.op_seq())
}

/// Fails with `code` if there are `commits`, and names the first of them. `what` says what is wrong
/// with them.
fn refuse_new_bookmark<'a>(
    name: &str,
    code: &'static str,
    what: &str,
    commits: impl IntoIterator<Item = &'a CommitId>,
) -> ApiResult<()> {
    let ids: Vec<String> = commits
        .into_iter()
        .map(|id| id.hex()[..12].to_owned())
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let more = if ids.len() > MAX_NAMED_COMMITS {
        ", …"
    } else {
        ""
    };
    let named = ids[..ids.len().min(MAX_NAMED_COMMITS)].join(", ");
    Err(ApiError::conflict(
        code,
        format!("{name} has commits {what}: {named}{more}"),
    ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::enums::ProjectRole;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;
    use ssh_key::Certificate;

    #[tokio::test]
    async fn the_project_ca_signs_a_certificate_for_the_configured_principals() {
        let f = ProjectFixture::new("alice/deploy").await;
        let project = f.project().await;
        let project_id = rows::project_id(&project);

        let (ca_row, _) = ensure_active_ca_key(&f.state, &project_id).await.unwrap();
        let ca_pub = PublicKey::from_openssh(&ca_row.public_key).unwrap();

        let pub_openssh = shelter_effects::agent::EphemeralKey::generate()
            .unwrap()
            .public_key()
            .unwrap();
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
    /// What anyone may have pushed to a bookmark doesn't start to deploy unseen.
    #[tokio::test]
    async fn a_new_deploy_bookmark_is_checked_with_what_is_on_it() {
        let f = ProjectFixture::new("alice/deploys").await;
        let maintainer = &f.bob.user;
        f.collaborate(maintainer, ProjectRole::Maintainer, false)
            .await;
        let mut objects = Objects::new();
        let base = objects.commit_files(1, &[], "trunk", &[("a.txt", "a\n")]);
        let own = objects.commit_files(2, &[&base], "unseen", &[("a.txt", "b\n")]);
        let bookmarks = [("main", &base), ("old", &base), ("staging", &own)];
        let bookmarks = bookmarks.map(|(name, commit)| update(name, None, Some(commit)));
        f.push(objects, bookmarks.to_vec()).await;
        let row = projects::find_by_path(&f.state.db, f.path).await;
        let row = row.unwrap().unwrap();
        let opened = effective_deploy_settings(&f.state.db, &row).await.unwrap();
        let opened = opened.view(maintainer);
        let save = async |viewer: &user::Model, names: &[&str], accept: bool| {
            let input = UpdateProjectDeploySettings {
                opened: opened.clone(),
                deploy_bookmarks: names.iter().map(|name| (*name).to_owned()).collect(),
                ssh_principals: Vec::new(),
                known_hosts: String::new(),
                allowed_deploy_hosts: Vec::new(),
                effect_timeout_secs: opened.effect_timeout_secs,
                dry_run_ssh_enabled: false,
                dry_run_ssh_principals: Vec::new(),
                accept_unreviewed: accept,
            };
            let row = projects::find_by_path(&f.state.db, f.path).await;
            let row = row.unwrap().unwrap();
            let wanted = normalized(&row, &input)?;
            let saved = save_deploy_settings(&f.state, viewer, &row, &input, &wanted).await?;
            Ok::<_, ApiError>(saved.unwrap().deploy_bookmarks)
        };
        let code = |result: ApiResult<Vec<String>>| result.unwrap_err().code;

        let staging = ["main", "staging"];
        for accept in [false, true] {
            let refused = save(maintainer, &staging, accept).await;
            assert_eq!(code(refused), "unreviewed_commits");
        }
        let owner = &f.alice.user;
        let asked = save(owner, &staging, false).await.unwrap_err();
        assert_eq!(asked.code, "confirm_unreviewed");
        // The page asks because of this code.
        let shown = treat::IntoError::into_error(asked)
            .code()
            .map(|code| code.as_str());
        assert_eq!(shown, Some("confirm-unreviewed"));
        f.configure(|row| row.trunk_merge_changes_signed = Set(true))
            .await;
        assert_eq!(code(save(owner, &staging, true).await), "unsigned_commits");
        f.configure(|row| row.trunk_merge_changes_signed = Set(false))
            .await;

        // A tag with the name of the commit doesn't stand for it.
        f.decoy_tag(&own, &base).await;
        let refused = save(maintainer, &staging, false).await.unwrap_err();
        assert_eq!(refused.code, "unreviewed_commits");
        let own = hex::encode(&own);
        assert!(refused.message.contains(&own[..12]), "{}", refused.message);

        // Trunk has all that is on `old`, and nothing is on `later` yet.
        let clean = ["main", "old", "later"];
        assert_eq!(save(maintainer, &clean, false).await.unwrap(), clean);
        // The same page again: `opened` is stale now.
        assert_eq!(code(save(owner, &staging, true).await), "stale_state");
        assert_eq!(save(maintainer, &["main"], false).await.unwrap(), clean);
    }
    /// Playpen refuses to start an effect with any host that it can't read, so none is stored.
    #[tokio::test]
    async fn deploy_hosts_are_those_that_playpen_takes() {
        let f = ProjectFixture::new("alice/hosts").await;
        let row = projects::find_by_path(&f.state.db, f.path).await;
        let row = row.unwrap().unwrap();
        let settings = effective_deploy_settings(&f.state.db, &row).await.unwrap();
        let opened = settings.view(&f.alice.user);
        let save = async |hosts: &[&str]| {
            let hosts = hosts.iter().map(|host| DeployHostEntry {
                host: (*host).to_owned(),
                allow_private: false,
            });
            let input = UpdateProjectDeploySettings {
                opened: opened.clone(),
                deploy_bookmarks: opened.deploy_bookmarks.clone(),
                ssh_principals: Vec::new(),
                known_hosts: String::new(),
                allowed_deploy_hosts: hosts.collect(),
                effect_timeout_secs: opened.effect_timeout_secs,
                dry_run_ssh_enabled: false,
                dry_run_ssh_principals: Vec::new(),
                accept_unreviewed: false,
            };
            let wanted = normalized(&row, &input)?;
            save_deploy_settings(&f.state, &f.alice.user, &row, &input, &wanted).await
        };
        for refused in ["10.0.0", "*.10.0.0.1", "0x7f.1", "*", "a..b", "host:0"] {
            let error = save(&["prod.example.com", refused]).await.unwrap_err();
            assert_eq!(error.code, "bad_deploy_host", "{refused}");
        }
        let hosts = [
            " Prod.Example.com.:22",
            "prod.example.com:22",
            "*.tailnet.ts.net",
            "[2001:DB8:0::1]:22",
        ];
        let saved = save(&hosts).await.unwrap().unwrap().allowed_deploy_hosts;
        let saved: Vec<&str> = saved.iter().map(|entry| entry.host.as_str()).collect();
        let expected = [
            "prod.example.com:22",
            "*.tailnet.ts.net",
            "[2001:db8::1]:22",
        ];
        assert_eq!(saved, expected);
    }
}
