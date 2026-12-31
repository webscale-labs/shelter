//! Audit log of the secrets of a project: each use by a CI job or effect, the apps that got them, and who
//! changed them. Also of the hosts of its apps, which are changed in the same way, and of the data of its app.

use sea_orm::entity::prelude::*;

use crate::server::enums::AppEnvironment;
use crate::server::typeid::{
    ProjectAppBackupId, ProjectId, ProjectSecretId, SecretAuditId, UserId,
};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "secret_audit_events")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: SecretAuditId,
    /// [`sync_schema`](crate::server::db::sync_schema) has its index, with the time.
    pub project_id: ProjectId,
    /// `None` for a change, and for a secret of apps, which is in another table.
    #[sea_orm(indexed)]
    pub secret_id: Option<ProjectSecretId>,
    /// Empty for a host of apps.
    pub secret_name: String,
    pub job_id: Option<i64>,
    pub host: String,
    /// 0 for a host of apps that names none, which is for 80 and 443.
    pub port: i32,
    /// Lowercase header name (HTTP), `"ssh_sign"` (SSH agent), `"file_mount"` (File secret), or
    /// `"use_unknown"`: a run had it that never said what it used. `"app_start"`: an app got it, with a row for
    /// each day, commit and environment. `"app_use"`: requests of an app to `host` got its value, counted in the same
    /// way. `"secret_set"`, `"secret_replaced"` and `"secret_deleted"`: `actor_id`
    /// did that. `"preview_allowed"` and `"preview_withdrawn"`: they allowed it for the preview of `commit_id`, or
    /// took that back. `"host_allowed"`, `"private_host_allowed"` and `"host_removed"`: they changed `host` of the
    /// apps, and the second one says that it may lead to private addresses. `"data_backed_up"`, `"data_restored"`,
    /// `"data_downloaded"`, `"data_deleted"`, `"data_resized"` and `"data_given_up"`: they did that with the data of the app, and
    /// `commit_id` is that of the backup.
    pub action: String,
    pub hit_count: i64,
    pub created_at: DateTimeUtc,
    /// Who changed the secret or host.
    #[sea_orm(indexed)]
    pub actor_id: Option<UserId>,
    /// Of the app that got the secret, or for which someone allowed the secret or host.
    pub commit_id: Option<String>,
    /// That of a secret or host of apps.
    pub environment: Option<AppEnvironment>,
    /// Of the data of an app. The backup may be gone.
    pub backup_id: Option<ProjectAppBackupId>,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "secret_id", to = "id", on_delete = "SetNull")]
    pub secret: BelongsTo<Option<super::project_secret::Entity>>,
    #[sea_orm(belongs_to, from = "actor_id", to = "id", on_delete = "SetNull")]
    pub actor: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
