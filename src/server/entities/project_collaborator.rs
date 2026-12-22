use sea_orm::entity::prelude::*;
use sea_orm::{ActiveValue, QuerySelect};
use shelter_proto::http::split_subproject_path;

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

#[async_trait::async_trait]
impl ActiveModelBehavior for ActiveModel {
    /// Refuses a collaborator of a subproject, whose roles are its parent's.
    async fn before_save<C>(self, db: &C, _insert: bool) -> Result<Self, DbErr>
    where
        C: ConnectionTrait,
    {
        if let ActiveValue::Set(id) = &self.project_id
            && let Some(path) = super::project::Entity::find_by_id(id.clone())
                .select_only()
                .column(super::project::Column::Path)
                .into_tuple::<String>()
                .one(db)
                .await?
            && let Some((parent, _)) = split_subproject_path(&path)
        {
            return Err(DbErr::Custom(format!(
                "{path} has the collaborators of {parent}; add them there"
            )));
        }
        Ok(self)
    }
}
