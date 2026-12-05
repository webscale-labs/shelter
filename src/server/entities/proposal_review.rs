//! SeaORM entity for `proposal_reviews`.
//!
//! `op_seq` is the operation the reviewer saw; the exact commits reviewed live in
//! `proposal_review_commits`.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalReviewState;
use crate::server::typeid::{ProposalId, ProposalMergeGroupId, ProposalReviewId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_reviews")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalReviewId,
    #[sea_orm(indexed)]
    pub proposal_id: ProposalId,
    #[sea_orm(indexed)]
    pub user_id: UserId,
    pub state: ProposalReviewState,
    pub content: Option<String>,
    pub op_seq: i64,
    pub target_group_id: Option<ProposalMergeGroupId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "Cascade")]
    pub user: BelongsTo<super::user::Entity>,
    #[sea_orm(belongs_to, from = "target_group_id", to = "id", on_delete = "SetNull")]
    pub target_group: BelongsTo<Option<super::proposal_merge_group::Entity>>,
    #[sea_orm(has_many)]
    pub commits: HasMany<super::proposal_review_commit::Entity>,
    #[sea_orm(has_many)]
    pub diff_comments: HasMany<super::proposal_diff_comment::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
