//! SeaORM entity for `proposal_revisions`: version `N` of a proposal's stack (`base_commit_id`..
//! `head_commit_id`) as recorded at operation `op_seq`. Versions are unique per proposal.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalRevisionTrigger;
use crate::server::typeid::{ProposalId, ProposalRevisionId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_revisions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalRevisionId,
    #[sea_orm(unique_key = "proposal_revision_proposal_version")]
    pub proposal_id: ProposalId,
    #[sea_orm(unique_key = "proposal_revision_proposal_version")]
    pub version: i32,
    pub op_seq: i64,
    pub head_commit_id: String,
    pub base_commit_id: String,
    pub trigger: ProposalRevisionTrigger,
    pub actor_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "actor_id", to = "id", on_delete = "SetNull")]
    pub actor: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
