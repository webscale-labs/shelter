//! SeaORM entity for `proposals`.

use sea_orm::entity::prelude::*;

use crate::server::enums::ProposalState;
use crate::server::typeid::{ProposalId, UserId, WorkItemId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposals")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalId,
    #[sea_orm(unique)]
    pub work_item_id: WorkItemId,
    #[sea_orm(indexed)]
    pub author_id: UserId,
    pub name: String,
    #[sea_orm(default_value = "")]
    pub body: String,
    pub state: ProposalState,
    pub from_bookmark: String,
    pub to_bookmark: String,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "work_item_id", to = "id", on_delete = "Cascade")]
    pub work_item: BelongsTo<super::work_item::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "Cascade")]
    pub author: BelongsTo<super::user::Entity>,
    #[sea_orm(has_many)]
    pub reviews: HasMany<super::proposal_review::Entity>,
    #[sea_orm(has_many, via = "proposal_issue")]
    pub issues: HasMany<super::issue::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
