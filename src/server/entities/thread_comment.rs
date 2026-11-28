//! SeaORM entity for `thread_comments`.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ThreadCommentId, UserId, WorkItemId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "thread_comments")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ThreadCommentId,
    #[sea_orm(indexed)]
    pub work_item_id: WorkItemId,
    #[sea_orm(indexed)]
    pub author_id: UserId,
    pub content: String,
    pub created_at: DateTimeUtc,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "work_item_id", to = "id", on_delete = "Cascade")]
    pub work_item: BelongsTo<super::work_item::Entity>,
    #[sea_orm(belongs_to, from = "author_id", to = "id", on_delete = "Cascade")]
    pub author: BelongsTo<super::user::Entity>,
    #[sea_orm(has_many)]
    pub revisions: HasMany<super::thread_comment_revision::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
