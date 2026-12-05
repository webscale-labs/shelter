//! SeaORM entity for `proposal_review_commits` (composite PK): the exact `(change_id, commit_id)`
//! snapshot a review covered. Both IDs are lower-case hex (change IDs in jj's reverse hex).

use sea_orm::entity::prelude::*;

use crate::server::typeid::ProposalReviewId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_review_commits")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub review_id: ProposalReviewId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub change_id: String,
    pub commit_id: String,
    #[sea_orm(belongs_to, from = "review_id", to = "id", on_delete = "Cascade")]
    pub review: BelongsTo<super::proposal_review::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
