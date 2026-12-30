//! Encrypted secret of the apps of a project, in production or in previews ([`crate::server::app_access`]).

use sea_orm::entity::prelude::*;

use crate::server::enums::{AppEnvironment, ProjectSecretKind};
use crate::server::typeid::{ProjectAppSecretId, ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_app_secrets")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectAppSecretId,
    #[sea_orm(indexed, unique_key = "project_app_secret_name")]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "project_app_secret_name")]
    pub environment: AppEnvironment,
    #[sea_orm(unique_key = "project_app_secret_name")]
    pub name: String,
    /// `http_header` or `file`.
    pub kind: ProjectSecretKind,
    /// The HTTP header that may have it. `None` for a file.
    pub header_name: Option<String>,
    /// JSON array of the validated host patterns that an HTTP secret may go to.
    pub allowed_hosts: Json,
    /// AES-256-GCM ciphertext authenticated with `project_id` as AAD (never returned via API).
    pub ciphertext: Vec<u8>,
    /// Incremented on every change, which restarts the apps that have it.
    pub version: i32,
    #[sea_orm(indexed)]
    pub created_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "created_by_id", to = "id", on_delete = "SetNull")]
    pub created_by: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
