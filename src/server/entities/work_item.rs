use sea_orm::entity::prelude::*;

use crate::server::enums::WorkItemKind;
use crate::server::typeid::{ProjectId, WorkItemId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "work_items")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: WorkItemId,
    #[sea_orm(unique_key = "work_item_project_scoped_id", indexed)]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "work_item_project_scoped_id")]
    pub scoped_id: i32,
    pub kind: WorkItemKind,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
