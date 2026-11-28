//! SeaORM entity for `labels`.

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
    #[sea_orm(default_value = "")]
    pub description: String,
    #[sea_orm(default_value = "#888888")]
    pub color: String,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(has_many, via = "work_item_label")]
    pub work_items: HasMany<super::work_item::Entity>,
    #[sea_orm(has_many, via = "issue_type_label")]
    pub issue_types: HasMany<super::issue_type::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
