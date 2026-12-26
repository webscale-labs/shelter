//! Encrypted per-project SSH certificate authority key (`agent-docs/nix-forge-plan.md` §2).
//!
//! Each project has its own ed25519 CA key so a leaked key affects only that project. Private key
//! seeds are encrypted at rest with `secrets.key` (AES-256-GCM with `project_id` as AAD).

use sea_orm::entity::prelude::*;

use crate::server::typeid::ProjectId;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "project_ssh_ca_keys")]
pub struct Model {
    /// `SHA256:<unpadded base64>`, as `ssh-keygen -l` prints it.
    #[sea_orm(primary_key, auto_increment = false)]
    pub fingerprint: String,
    #[sea_orm(indexed)]
    pub project_id: ProjectId,
    /// OpenSSH one-line public key (`ssh-ed25519 <base64>`), without comment.
    pub public_key: String,
    /// AES-256-GCM envelope encrypting the 32-byte ed25519 seed with `project_id` as AAD.
    pub ciphertext: Vec<u8>,
    pub created_at: DateTimeUtc,
    pub retired_at: Option<DateTimeUtc>,
    pub revoked_at: Option<DateTimeUtc>,
    #[sea_orm(belongs_to, from = "project_id", to = "id", on_delete = "Cascade")]
    pub project: BelongsTo<super::project::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
