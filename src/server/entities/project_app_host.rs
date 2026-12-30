//! A host that the apps of a project may reach, in production or in previews ([`crate::server::app_hosts`]).

use sea_orm::entity::prelude::*;

use crate::server::enums::AppEnvironment;
use crate::server::typeid::{ProjectAppHostId, ProjectId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_app_hosts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: ProjectAppHostId,
    #[sea_orm(indexed, unique_key = "project_app_host_name")]
    pub project_id: ProjectId,
    #[sea_orm(unique_key = "project_app_host_name")]
    pub environment: AppEnvironment,
    /// As [`app_host`](crate::server::app_hosts::app_host) gives it. Without a port, it is for 80 and 443.
    #[sea_orm(unique_key = "project_app_host_name")]
    pub host: String,
    /// An admin allowed that it leads to a private address.
    pub allow_private: bool,
    #[sea_orm(indexed)]
    pub created_by_id: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
    #[sea_orm(belongs_to, from = "created_by_id", to = "id", on_delete = "SetNull")]
    pub created_by: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
