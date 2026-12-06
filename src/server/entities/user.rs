//! SeaORM entity for `users`.

use sea_orm::entity::prelude::*;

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
    #[sea_orm(has_many)]
    pub projects: HasMany<super::project::Entity>,
    #[sea_orm(has_many)]
    pub collaborations: HasMany<super::project_collaborator::Entity>,
    #[sea_orm(has_many)]
    pub issues: HasMany<super::issue::Entity>,
    #[sea_orm(has_many)]
    pub proposals: HasMany<super::proposal::Entity>,
    #[sea_orm(has_many)]
    pub proposal_reviews: HasMany<super::proposal_review::Entity>,
    #[sea_orm(has_many)]
    pub proposal_diff_comments: HasMany<super::proposal_diff_comment::Entity>,
    #[sea_orm(has_many)]
    pub proposal_file_views: HasMany<super::proposal_file_view::Entity>,
    #[sea_orm(has_many)]
    pub proposal_change_reviews: HasMany<super::proposal_change_review::Entity>,
    #[sea_orm(has_many)]
    pub thread_comments: HasMany<super::thread_comment::Entity>,
    #[sea_orm(has_many)]
    pub issue_upvotes: HasMany<super::issue_upvote::Entity>,
    #[sea_orm(has_many)]
    pub issue_assignees: HasMany<super::issue_assignee::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
