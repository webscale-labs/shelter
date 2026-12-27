//! Server admins invite contributors by GitHub username (`github_login`, stored lowercased).
//! When an invited user signs in via GitHub OAuth for the first time, the identity gate admits
//! them and the callback marks their invite as accepted.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{ServerInviteId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "server_invites")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ServerInviteId,
    #[sea_orm(unique)]
    pub github_login: String,
    #[sea_orm(indexed)]
    pub invited_by_user_id: Option<UserId>,
    #[sea_orm(indexed)]
    pub accepted_user_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    pub accepted_at: Option<DateTimeUtc>,
    #[sea_orm(
        belongs_to,
        relation_enum = "InvitedBy",
        from = "invited_by_user_id",
        to = "id",
        on_delete = "SetNull"
    )]
    pub invited_by: HasOne<super::user::Entity>,
    #[sea_orm(
        belongs_to,
        relation_enum = "AcceptedUser",
        from = "accepted_user_id",
        to = "id",
        on_delete = "SetNull"
    )]
    pub accepted_user: HasOne<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
