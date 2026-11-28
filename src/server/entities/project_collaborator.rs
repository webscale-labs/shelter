//! SeaORM entity for `project_collaborators`.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProjectRole;
use crate::server::typeid::{ProjectCollaboratorId, ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_collaborators")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectCollaboratorId,
    #[sea_orm(unique_key = "project_collaborator_project_user", indexed)]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "project_collaborator_project_user", indexed)]
    pub user_id: UserId,
    pub role: ProjectRole,
    #[sea_orm(default_value = false)]
    pub pending_invite: bool,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "Cascade")]
    pub user: BelongsTo<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
