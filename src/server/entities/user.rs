use sea_orm::Select;
use sea_orm::entity::prelude::*;
use sea_orm::sea_query::{ExprTrait as _, Func};

use crate::server::typeid::UserId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "users")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: UserId,
    pub display_name: String,
    #[sea_orm(unique)]
    pub username: String,
    #[sea_orm(unique)]
    pub email: String,
    #[sea_orm(default_value = "")]
    pub bio: String,
    /// A Shelter profile edit takes precedence over GitHub's display name and bio.
    #[sea_orm(default_value = false)]
    pub profile_customized: bool,
    pub avatar_url: Option<String>,
    #[sea_orm(default_value = false)]
    pub is_admin: bool,
    pub created_at: DateTimeUtc,
}

impl ActiveModelBehavior for ActiveModel {}

impl Entity {
    /// The users whose username is `login`, compared case-insensitively. Usernames are unique
    /// only case-sensitively: after GitHub renames, `Alice` and `alice` can both exist.
    pub fn find_by_username_ci(login: &str) -> Select<Entity> {
        Self::find().filter(
            Expr::expr(Func::lower(Expr::col(Column::Username))).eq(login.to_ascii_lowercase()),
        )
    }
}
