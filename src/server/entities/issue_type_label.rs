//! SeaORM entity for `issue_type_labels` (composite PK).

use sea_orm::entity::prelude::*;

use crate::server::typeid::{IssueTypeId, LabelId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "issue_type_labels")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub issue_type_id: IssueTypeId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub label_id: LabelId,
    #[sea_orm(belongs_to, from = "issue_type_id", to = "id", on_delete = "Cascade")]
    pub issue_type: BelongsTo<super::issue_type::Entity>,
    #[sea_orm(belongs_to, from = "label_id", to = "id", on_delete = "Cascade")]
    pub label: BelongsTo<super::label::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
