//! Every proposal has one unmerged tail row (`boundary_change_id = None`), one row per cut point
//! (`boundary_change_id` is the change ID of the group's top commit), and one frozen row per merged
//! group. The `merged_*` columns are set when a group lands.

use sea_orm::entity::prelude::*;

use crate::server::enums::{ProposalGroupState, ProposalMergeStrategy};
use crate::server::typeid::{ProposalId, ProposalMergeGroupId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "proposal_merge_groups")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProposalMergeGroupId,
    #[sea_orm(indexed)]
    pub proposal_id: ProposalId,
    pub title: Option<String>,
    pub state: ProposalGroupState,
    /// Change ID (reverse hex) of the cut point closing this group; `None` for the tail group.
    pub boundary_change_id: Option<String>,
    /// Position among the proposal's merged groups (1 for the first group that landed).
    pub merge_order: Option<i32>,
    pub merge_strategy: Option<ProposalMergeStrategy>,
    #[sea_orm(indexed)]
    pub merged_by_id: Option<UserId>,
    pub merged_op_seq: Option<i64>,
    pub merged_base_commit_id: Option<String>,
    pub merged_head_commit_id: Option<String>,
    /// Change IDs (reverse hex) that landed with the group, as a JSON array of strings.
    pub merged_change_ids: Option<Json>,
    pub merged_at: Option<DateTimeUtc>,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "proposal_id", to = "id", on_delete = "Cascade")]
    pub proposal: BelongsTo<super::proposal::Entity>,
    #[sea_orm(belongs_to, from = "merged_by_id", to = "id", on_delete = "SetNull")]
    pub merged_by: BelongsTo<Option<super::user::Entity>>,
    #[sea_orm(has_many)]
    pub reviews: HasMany<super::proposal_review::Entity>,
    #[sea_orm(has_many)]
    pub landed_commits: HasMany<super::proposal_landed_commit::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
