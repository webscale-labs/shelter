//! SeaORM entity for `thread_comment_revisions`.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ThreadCommentId, ThreadCommentRevisionId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "thread_comment_revisions")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ThreadCommentRevisionId,
    #[sea_orm(indexed)]
    pub thread_comment_id: ThreadCommentId,
    pub previous_content: String,
    pub created_at: DateTimeUtc,
    #[sea_orm(
        belongs_to,
        from = "thread_comment_id",
        to = "id",
        on_delete = "Cascade"
    )]
    pub thread_comment: BelongsTo<super::thread_comment::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
