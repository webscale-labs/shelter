//! SeaORM entity for `proposals`.
//!
//! A proposal asks to land `source_ref` onto the bookmark `to_bookmark`. `source_ref` is a bookmark
//! name for [`ProposalSourceKind::Bookmark`] proposals and the hidden proposal ref `pr-N` for
//! [`ProposalSourceKind::Anonymous`] ones. `source_ref` is indexed but not unique: closed and
//! merged proposals keep the bookmark name they were opened from.

use sea_orm::entity::prelude::*;

use crate::server::enums::{ProposalSourceKind, ProposalState};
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
    pub source_kind: ProposalSourceKind,
    #[sea_orm(indexed)]
    pub source_ref: String,
    pub to_bookmark: String,
    /// Sequence number of the operation that merged or closed the proposal.
    pub last_op_seq: Option<i64>,
    /// Intent of a server merge in flight (planned targets and approval remaps), finished or
    /// dropped by the operation-log indexer.
    pub pending_merge: Option<Json>,
    pub merged_at: Option<DateTimeUtc>,
    pub closed_at: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "work_item_id", to = "id", on_delete = "Cascade")]
    pub work_item: BelongsTo<super::work_item::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "Cascade")]
    pub author: BelongsTo<super::user::Entity>,
    #[sea_orm(has_many)]
    pub merge_groups: HasMany<super::proposal_merge_group::Entity>,
    #[sea_orm(has_many)]
    pub reviews: HasMany<super::proposal_review::Entity>,
    #[sea_orm(has_many)]
    pub diff_threads: HasMany<super::proposal_diff_thread::Entity>,
    #[sea_orm(has_many)]
    pub file_views: HasMany<super::proposal_file_view::Entity>,
    #[sea_orm(has_many)]
    pub change_reviews: HasMany<super::proposal_change_review::Entity>,
    #[sea_orm(has_many)]
    pub revisions: HasMany<super::proposal_revision::Entity>,
    #[sea_orm(has_many)]
    pub events: HasMany<super::proposal_event::Entity>,
    #[sea_orm(has_many, via = "proposal_issue")]
    pub issues: HasMany<super::issue::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
