//! For whom this server signed a commit ([`crate::server::server_signing`]). The signature alone
//! makes a commit verified; the row only says more about it. It is written before the commit is
//! published, so a merge that failed can leave rows of commits that don't exist.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "server_signatures")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: ProjectId,
    /// Lower-case hex.
    #[sea_orm(primary_key, auto_increment = false)]
    pub commit_id: String,
    /// The user whose action made the commit.
    #[sea_orm(indexed)]
    pub user_id: Option<UserId>,
    /// `[username]`: who had signed the commits that this one replaced, as they were called then.
    pub original_signers: Json,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "SetNull")]
    pub user: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
