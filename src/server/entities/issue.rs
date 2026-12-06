//! SeaORM entity for `issues`.

use sea_orm::entity::prelude::*;

use crate::server::enums::IssueState;
use crate::server::typeid::{IssueId, IssueTypeId, ThreadCommentId, UserId, WorkItemId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "issues")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: IssueId,
    #[sea_orm(unique)]
    pub work_item_id: WorkItemId,
    #[sea_orm(indexed)]
    pub author_id: UserId,
    #[sea_orm(indexed)]
    pub issue_type_id: Option<IssueTypeId>,
    pub name: String,
    #[sea_orm(default_value = "")]
    pub body: String,
    pub form_values: Option<Json>,
    /// The reply a maintainer or the author marked as answering a question.
    pub answer_comment_id: Option<ThreadCommentId>,
    pub state: IssueState,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "work_item_id", to = "id", on_delete = "Cascade")]
    pub work_item: BelongsTo<super::work_item::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "Cascade")]
    pub author: BelongsTo<super::user::Entity>,
    #[sea_orm(belongs_to, from = "issue_type_id", to = "id", on_delete = "SetNull")]
    pub issue_type: BelongsTo<Option<super::issue_type::Entity>>,
    #[sea_orm(
        belongs_to,
        from = "answer_comment_id",
        to = "id",
        on_delete = "SetNull"
    )]
    pub answer_comment: BelongsTo<Option<super::thread_comment::Entity>>,
    #[sea_orm(has_many)]
    pub upvotes: HasMany<super::issue_upvote::Entity>,
    #[sea_orm(has_many)]
    pub assignees: HasMany<super::issue_assignee::Entity>,
    #[sea_orm(has_many, via = "proposal_issue")]
    pub proposals: HasMany<super::proposal::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
