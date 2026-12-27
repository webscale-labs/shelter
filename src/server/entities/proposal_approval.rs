//! The commits of a proposal that a reviewer approves now, for its merge gates: a verdict takes the
//! place of the user's earlier ones on the same changes, whose reviews keep what they covered in
//! `proposal_review_commits`. Both IDs are lower-case hex (change IDs in jj's reverse hex).

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProposalId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_approvals")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub proposal_id: ProposalId,
    #[sea_orm(primary_key, auto_increment = false)]
    pub change_id: String,
    /// More than one commit of the stack can have the change.
    #[sea_orm(primary_key, auto_increment = false)]
    pub commit_id: String,
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub user_id: UserId,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "Cascade")]
    pub user: BelongsTo<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
