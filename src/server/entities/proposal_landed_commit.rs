//! What a merge rewrote: a commit of a proposal, and the commit that landed for it, or that took its
//! place in the rest of the proposal, to land later. A stack that still has the old commit leaves it
//! out by following these to a commit of the target ([`crate::server::proposals::stack`]). Both IDs are
//! lower-case hex. A commit that landed as it is has no row, since the target has it.

use sea_orm::entity::prelude::*;

use crate::server::typeid::ProposalMergeGroupId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_landed_commits")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub commit_id: String,
    /// The group that it landed with; for the rest of the proposal, the last one that landed.
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub group_id: ProposalMergeGroupId,
    /// For `squash`, the squashed commit. A commit of the rest hasn't landed yet.
    pub landed_commit_id: String,
    #[sea_orm(belongs_to, from = "group_id", to = "id", on_delete = "Cascade")]
    pub group: BelongsTo<super::proposal_merge_group::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
