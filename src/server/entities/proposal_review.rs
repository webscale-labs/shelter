//! SeaORM entity for `proposal_reviews`.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalReviewState;
use crate::server::typeid::{ProposalId, ProposalReviewId, UserId};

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
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "Cascade")]
    pub user: BelongsTo<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
