//! SeaORM entity for `issue_types`.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{IssueTypeId, ProjectId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "issue_types")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: IssueTypeId,
    #[sea_orm(unique_key = "issue_type_project_name", indexed)]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "issue_type_project_name")]
    pub name: String,
    pub description: String,
    pub form_title: String,
    pub form_intro: Option<String>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(has_many)]
    pub form_fields: HasMany<super::issue_type_form_field::Entity>,
    #[sea_orm(has_many, via = "issue_type_label")]
    pub labels: HasMany<super::label::Entity>,
    #[sea_orm(has_many)]
    pub issues: HasMany<super::issue::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
