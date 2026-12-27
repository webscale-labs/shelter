use sea_orm::entity::prelude::*;

use crate::server::typeid::{ProjectId, UserId};

/// Extra HTTPS host allowlisted for a project's Nix source fetch VMs (for self-hosted Git,
/// GitLab, SourceHut, or tarball servers). `allow_private` requires instance-admin approval.
#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_fetch_hosts")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: ProjectId,
    /// Canonical lowercase `hostname` or `hostname:port` (port omitted when 443).
    #[sea_orm(primary_key, auto_increment = false)]
    pub host: String,
    /// Admin-approved permission to connect to private/CGNAT/ULA IPs for this host only.
    #[sea_orm(default_value = false)]
    pub allow_private: bool,
    #[sea_orm(indexed)]
    pub created_by: Option<UserId>,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: HasOne<super::project::Entity>,
    #[sea_orm(belongs_to, from = "created_by", to = "id", on_delete = "SetNull")]
    pub creator: BelongsTo<Option<super::user::Entity>>,
}

impl ActiveModelBehavior for ActiveModel {}
