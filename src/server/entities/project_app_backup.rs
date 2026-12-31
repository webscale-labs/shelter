//! A backup of the data of a project's production app ([`crate::server::app_backups`]).

use sea_orm::entity::prelude::*;

use crate::server::enums::BackupKind;
use crate::server::typeid::{ProjectAppBackupId, ProjectId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_app_backups")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectAppBackupId,
    #[sea_orm(indexed)]
    pub project_id: ProjectId,
    pub kind: BackupKind,
    /// The name of the disk that it is a copy of. An app gets another one with each restore of its data.
    #[sea_orm(default_value = "")]
    pub disk: String,
    /// The commit whose program had the data.
    pub commit_id: Option<String>,
    pub disk_mib: i64,
    /// When the file of the disk had changed last before it was copied, in microseconds since the epoch.
    pub changed_at: i64,
    pub created_at: DateTimeUtc,
    /// The key that its bytes are encrypted with, itself encrypted with `secrets.key` for this row alone.
    pub key: Vec<u8>,
    /// The asset with its bytes. Without one, the copy of the disk still waits beside it.
    pub asset_id: Option<String>,
    /// That of the data, as [`pack`](crate::server::backup_format::pack) gives it.
    pub sha256: Option<Vec<u8>>,
    pub stored_bytes: i64,
    /// When all of it was read back from the store. Until then it is no backup.
    pub verified_at: Option<DateTimeUtc>,
    /// Why it could not be stored so far.
    pub error: Option<String>,
    /// When an app last started on it, as a test, or didn't.
    pub tested_at: Option<DateTimeUtc>,
    /// The deployment of that, which may be gone by now.
    pub tested_deployment: Option<i64>,
    /// Why it didn't.
    pub test_error: Option<String>,
    /// When it goes, as someone deleted the data.
    pub expires_at: Option<DateTimeUtc>,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
