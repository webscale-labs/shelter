//! Explicit permission allowing `consumer_project_id`'s CI jobs to export pinned trees from a
//! private `target_project_id` (see `agent-docs/combined-checks.md#trust`).

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_input_grants")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub target_project_id: ProjectId,
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub consumer_project_id: ProjectId,
    #[sea_orm(indexed)]
    pub granted_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(
        belongs_to,
        relation_enum = "TargetProject",
        from = "target_project_id",
        to = "id",
        on_delete = "Cascade"
    )]
    pub target_project: BelongsTo<super::project::Entity>,
    #[sea_orm(
        belongs_to,
        relation_enum = "ConsumerProject",
        from = "consumer_project_id",
        to = "id",
        on_delete = "Cascade"
    )]
    pub consumer_project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "granted_by_id", to = "id", on_delete = "SetNull")]
    pub granted_by: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
