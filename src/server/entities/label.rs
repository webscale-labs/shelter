use sea_orm::entity::prelude::*;

use crate::server::typeid::{LabelId, ProjectId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "labels")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: LabelId,
    #[sea_orm(unique_key = "label_project_name", indexed)]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "label_project_name")]
    pub name: String,
    #[sea_orm(default_value = "#888888")]
    pub color: String,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
