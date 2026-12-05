//! SeaORM entity for `proposal_diff_threads`: an inline diff comment thread anchored to the change
//! that last touched the line, so the thread follows rewrites of that change.
//!
//! `db::sync_schema` adds the composite index `(proposal_id, change_id)`.

use sea_orm::entity::prelude::*;

use crate::server::enums::DiffSide;
use crate::server::typeid::{ProposalDiffThreadId, ProposalId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_diff_threads")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalDiffThreadId,
    #[sea_orm(indexed)]
    pub proposal_id: ProposalId,
    pub change_id: String,
    pub file_path: String,
    pub side: DiffSide,
    pub line: i32,
    pub original_commit_id: String,
    pub original_revision_version: i32,
    pub resolved_at: Option<DateTimeUtc>,
    pub resolved_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "resolved_by_id", to = "id", on_delete = "SetNull")]
    pub resolved_by: BelongsTo<Option<super::user::Entity>>,
    #[sea_orm(has_many)]
    pub comments: HasMany<super::proposal_diff_comment::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
