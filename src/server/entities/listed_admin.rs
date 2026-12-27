//! The logins of `SHELTER_ADMIN_GITHUB_LOGINS` that an account has used. The first GitHub account
//! that signs in with a listed login becomes a server admin, once; GitHub gives a login that its
//! owner renamed or deleted to anyone, and nobody else gets the role with it.

use sea_orm::entity::prelude::*;

use crate::server::typeid::UserId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "listed_admins")]
pub struct Model {
    /// Lowercase.
    #[sea_orm(primary_key, auto_increment = false)]
    pub github_login: String,
    /// GitHub's numeric ID of the account, which never changes.
    pub github_id: String,
    #[sea_orm(indexed)]
    pub user_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "SetNull")]
    pub user: HasOne<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
