//! Encrypted per-project write-only secret (`agent-docs/nix-forge-plan.md` §1).

use sea_orm::entity::prelude::*;

use crate::server::enums::{ProjectSecretKind, SecretAvailability};
use crate::server::typeid::{ProjectId, ProjectSecretId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_secrets")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectSecretId,
    #[sea_orm(indexed, unique_key = "project_secret_project_name")]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "project_secret_project_name")]
    pub name: String,
    pub kind: ProjectSecretKind,
    /// Optional HTTP header name to scope placeholder substitution (empty/None = any header).
    pub header_name: Option<String>,
    /// JSON array of validated host patterns (e.g. `["api.example.com", "deploy.internal:22"]`).
    pub allowed_hosts: Json,
    pub availability: SecretAvailability,
    /// AES-256-GCM ciphertext authenticated with `project_id` as AAD (never returned via API).
    pub ciphertext: Vec<u8>,
    /// Optional non-secret dry-run value used in scratch runs (`None` denies egress / uses sink).
    pub dry_run_value: Option<String>,
    /// Monotonically incremented on every secret edit; used to key/invalidate private caches.
    pub version: i32,
    #[sea_orm(indexed)]
    pub created_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    pub last_used_at: Option<DateTimeUtc>,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "created_by_id", to = "id", on_delete = "SetNull")]
    pub created_by: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
