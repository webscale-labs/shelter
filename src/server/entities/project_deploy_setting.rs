//! Per-project deploy and Hercules CI effect settings (`agent-docs/nix-forge-plan.md` §2, §6, §7).

use sea_orm::entity::prelude::*;

use crate::server::typeid::ProjectId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_deploy_settings")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub project_id: ProjectId,
    /// JSON array of bookmark names eligible to trigger push effects (defaults to trunk).
    pub deploy_bookmarks: Json,
    /// JSON array of SSH user certificate principals granted to deploy effects.
    pub ssh_principals: Json,
    /// Non-secret OpenSSH `known_hosts` lines verified inside effect sandboxes.
    pub known_hosts: String,
    /// JSON array of `{ "host": "...", "allow_private": bool }` deploy target egress entries.
    pub allowed_deploy_hosts: Json,
    /// Default effect timeout in seconds (`60..=3600`).
    pub effect_timeout_secs: i32,
    /// Opt-in flag allowing scratch runs to open SSH connections with dry-run principals (§7).
    pub dry_run_ssh_enabled: bool,
    /// JSON array of SSH user certificate principals used only during opted-in scratch runs.
    pub dry_run_ssh_principals: Json,
    pub updated_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
