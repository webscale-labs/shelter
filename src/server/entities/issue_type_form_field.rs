//! SeaORM entity for `issue_type_form_fields` (composite PK).

use sea_orm::entity::prelude::*;

use crate::server::enums::FormFieldType;
use crate::server::typeid::IssueTypeId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "issue_type_form_fields")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub issue_type_id: IssueTypeId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub order: i32,
    pub label: String,
    pub description: Option<String>,
    #[sea_orm(default_value = false)]
    pub required: bool,
    #[sea_orm(column_name = "type")]
    pub field_type: FormFieldType,
    pub options: Option<Json>,
    #[sea_orm(belongs_to, from = "issue_type_id", to = "id", on_delete = "Cascade")]
    pub issue_type: BelongsTo<super::issue_type::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
