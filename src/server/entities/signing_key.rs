//! SeaORM entity for `signing_keys`.
//!
//! The SSH public keys a user signs commits with (jj's `ssh` signing backend, Git's `gpgsig`
//! SSH signatures). A commit whose signature verifies with one of them counts as signed by that
//! user ([`crate::server::signing`]). A key belongs to one user: its SHA-256 `fingerprint` is
//! unique across the server.

use sea_orm::entity::prelude::*;

use crate::server::typeid::{SigningKeyId, UserId};

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "signing_keys")]
pub struct Model {
    #[sea_orm(primary_key, auto_increment = false)]
    pub id: SigningKeyId,
    #[sea_orm(indexed)]
    pub user_id: UserId,
    pub title: String,
    /// The OpenSSH algorithm name, such as `ssh-ed25519`.
    pub key_type: String,
    /// The key in OpenSSH one-line form, `<algorithm> <base64>`, without its comment.
    pub public_key: String,
    /// `SHA256:<unpadded base64>`, as `ssh-keygen -l` prints it.
    #[sea_orm(unique)]
    pub fingerprint: String,
    pub created_at: DateTimeUtc,
    #[sea_orm(belongs_to, from = "user_id", to = "id", on_delete = "Cascade")]
    pub user: BelongsTo<super::user::Entity>,
}

impl ActiveModelBehavior for ActiveModel {}
