//! Replies inside a diff thread. A pending comment (`is_pending`) belongs to a review not yet
//! submitted.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{
    ProposalDiffCommentId, ProposalDiffThreadId, ProposalReviewId, UserId,
};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_diff_comments")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalDiffCommentId,
    #[sea_orm(indexed)]
    pub thread_id: ProposalDiffThreadId,
    #[sea_orm(indexed)]
    pub author_id: UserId,
    #[sea_orm(indexed)]
    pub review_id: Option<ProposalReviewId>,
    #[sea_orm(default_value = false)]
    pub is_pending: bool,
    pub body: String,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "thread_id", to = "id", on_delete = "Cascade")]
    pub thread: BelongsTo<super::proposal_diff_thread::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "Cascade")]
    pub author: BelongsTo<super::user::Entity>,
    #[sea_orm(belongs_to, from = "review_id", to = "id", on_delete = "SetNull")]
    pub review: BelongsTo<Option<super::proposal_review::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
