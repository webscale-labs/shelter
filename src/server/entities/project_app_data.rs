//! The disk with the stored data of a project's production app ([`crate::server::app_data`]).

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectAppBackupId, ProjectId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_app_data")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: ProjectId,
    /// The name of its file in the project's directory. Only a disk that is formatted has a row.
    pub disk: String,
    /// The backup that the disk was made from, which may be gone by now.
    pub made_from: Option<ProjectAppBackupId>,
    pub size_mib: i64,
    /// The deployment whose program had it last, which may be gone by now. IDs are never used again.
    pub last_deployment: Option<i64>,
    /// The commit of that.
    pub last_commit: Option<String>,
    /// The backups of what each deployment had when it lost the data, as a JSON object: by the ID of the deployment,
    /// the ID of the backup, which may be gone by now.
    pub befores: Option<String>,
    /// Whether the program of `last_deployment` started with it, or it is its own from a backup. Until then, it is
    /// what another deployment left.
    #[sea_orm(default_value = false)]
    pub has_started: bool,
    /// When a program last started with it.
    pub ran_at: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
