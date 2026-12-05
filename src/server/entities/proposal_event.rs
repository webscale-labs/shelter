//! SeaORM entity for `proposal_events`: the activity timeline entries (cut changes, group updates,
//! state changes) interleaved with the proposal's `thread_comments`.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalEventKind;
use crate::server::typeid::{ProposalEventId, ProposalId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_events")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalEventId,
    #[sea_orm(indexed)]
    pub proposal_id: ProposalId,
    pub actor_id: Option<UserId>,
    pub kind: ProposalEventKind,
    pub payload: Option<Json>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "actor_id", to = "id", on_delete = "SetNull")]
    pub actor: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
