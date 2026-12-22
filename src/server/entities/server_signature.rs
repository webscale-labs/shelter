//! Whose work a commit is that this server signed ([`crate::server::server_signing`]). The
//! signature counts only with a row, in any project, and while everyone the row names does. It is
//! written before the commit is published, so a merge that failed can leave rows of commits that
//! don't exist. Deleting a project deletes its rows.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "server_signatures")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: ProjectId,
    /// Lower-case hex. Read across projects, hence the index.
    #[sea_orm(primary_key, auto_increment = false, indexed)]
    pub commit_id: String,
    /// The user whose action made the commit.
    #[sea_orm(indexed)]
    pub user_id: Option<UserId>,
    /// `[{user_id, key, elsewhere}]`, the
    /// [`Original`](crate::server::server_signing::Original)s: whose work the commits were that
    /// this one replaced. Empty when it replaced none, so it is the work of `user_id`. The first
    /// version kept `[username]`, which names nobody reliably, so such a row counts for nothing.
    pub original_signers: Json,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "SetNull")]
    pub user: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
