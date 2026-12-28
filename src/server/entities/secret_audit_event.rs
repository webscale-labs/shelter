//! Audit log recording each time a CI job or effect uses a project secret.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, ProjectSecretId, SecretAuditId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "secret_audit_events")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: SecretAuditId,
    #[sea_orm(indexed)]
    pub project_id: ProjectId,
    #[sea_orm(indexed)]
    pub secret_id: Option<ProjectSecretId>,
    pub secret_name: String,
    pub job_id: Option<i64>,
    pub host: String,
    pub port: i32,
    /// Lowercase header name (HTTP), `"ssh_sign"` (SSH agent), `"file_mount"` (File secret), or
    /// `"use_unknown"`: a run had it that never said what it used.
    pub action: String,
    pub hit_count: i64,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "secret_id", to = "id", on_delete = "SetNull")]
    pub secret: BelongsTo<Option<super::project_secret::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
