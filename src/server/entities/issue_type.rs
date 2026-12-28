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
}

impl ActiveModelBehavior for ActiveModel {}
