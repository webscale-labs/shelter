//! SeaORM entity for `work_item_labels` (composite PK).

use sea_orm::entity::prelude::*;

use crate::server::typeid::{LabelId, WorkItemId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "work_item_labels")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub work_item_id: WorkItemId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub label_id: LabelId,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "work_item_id", to = "id", on_delete = "Cascade")]
    pub work_item: BelongsTo<super::work_item::Entity>,
    #[sea_orm(belongs_to, from = "label_id", to = "id", on_delete = "Cascade")]
    pub label: BelongsTo<super::label::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
