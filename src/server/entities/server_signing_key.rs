//! The public keys this server signs commits with ([`crate::server::server_signing`]): the
//! current one and the ones it replaced. The private key of the current one is a file in the data
//! directory. A retired key signs nothing new, and its signatures stay valid; those of a revoked
//! key don't verify.

use sea_orm::entity::prelude::*;

#[sea_orm::model]
#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
#[sea_orm(table_name = "server_signing_keys")]
pub struct Model {
    /// `SHA256:<unpadded base64>`, as `ssh-keygen -l` prints it.
    #[sea_orm(primary_key, auto_increment = false)]
    pub fingerprint: String,
    /// The key in OpenSSH one-line form, `<algorithm> <base64>`, without a comment.
    pub public_key: String,
    pub created_at: DateTimeUtc,
    pub retired_at: Option<DateTimeUtc>,
    pub revoked_at: Option<DateTimeUtc>,
}

impl ActiveModelBehavior for ActiveModel {}
