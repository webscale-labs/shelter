//! A link from one proposal to another, in the same project or another one
//! ([`crate::server::proposals::links`]). A pair has at most one link in each direction.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalLinkKind;
use crate::server::typeid::{ProposalId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_links")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub from_proposal_id: ProposalId,
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub to_proposal_id: ProposalId,
    pub kind: ProposalLinkKind,
    #[sea_orm(indexed)]
    pub created_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(
        belongs_to,
        relation_enum = "FromProposal",
        from = "from_proposal_id",
        to = "id",
        on_delete = "Cascade"
    )]
    pub from_proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(
        belongs_to,
        relation_enum = "ToProposal",
        from = "to_proposal_id",
        to = "id",
        on_delete = "Cascade"
    )]
    pub to_proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "created_by_id", to = "id", on_delete = "SetNull")]
    pub created_by: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
