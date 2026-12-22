use sea_orm::entity::prelude::*;

use crate::server::enums::ProjectRole;
use crate::server::typeid::{ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "projects")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectId,
    #[sea_orm(indexed)]
    pub owner_id: Option<UserId>,
    #[sea_orm(unique)]
    pub path: String,
    pub name: String,
    #[sea_orm(default_value = "")]
    pub description: String,
    #[sea_orm(default_value = "main")]
    pub default_bookmark: String,
    pub trunk_merge_role: ProjectRole,
    #[sea_orm(default_value = 1)]
    pub trunk_merge_approvals_required: i32,
    #[sea_orm(default_value = true)]
    pub trunk_merge_checks_pass: bool,
    #[sea_orm(default_value = false)]
    pub trunk_merge_changes_signed: bool,
    /// Commits this server signed count as signed. Without it, only signatures by users' own
    /// keys do.
    #[sea_orm(default_value = true)]
    pub trunk_merge_server_signed: bool,
    #[sea_orm(default_value = true)]
    pub trunk_merge_no_conflicts: bool,
    #[sea_orm(default_value = true)]
    pub trunk_moved_by_admin_push: bool,
    #[sea_orm(default_value = 0)]
    pub op_seq: i64,
    /// Last operation the proposal operation-log indexer has processed.
    #[sea_orm(default_value = 0)]
    pub proposals_op_seq: i64,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "owner_id", to = "id", on_delete = "SetNull")]
    pub owner: BelongsTo<Option<super::user::Entity>>,
    #[sea_orm(has_many)]
    pub collaborators: HasMany<super::project_collaborator::Entity>,
    #[sea_orm(has_many)]
    pub work_items: HasMany<super::work_item::Entity>,
    #[sea_orm(has_many)]
    pub labels: HasMany<super::label::Entity>,
    #[sea_orm(has_many)]
    pub issue_types: HasMany<super::issue_type::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
