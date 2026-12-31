//! The server facts of the home page.

use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::error::ApiResult;
use crate::server::{backup_status, restore, tokens};

/// The server version and where it keeps the projects, and what the viewer has to look at.
#[treat::schema]
pub struct Overview {
    pub version: String,
    /// Where the server keeps its projects, such as a directory or an S3 bucket.
    pub store: String,
    /// What is wrong with the backups of the server. Only for its admins.
    pub backup_problem: Option<String>,
    /// Whether the server was restored from a backup and waits for an admin to look. Only for its admins.
    pub is_held: bool,
    /// How many access tokens of the viewer are paused until they confirm them, as the server was restored.
    pub paused: i64,
}

#[treat::rpc]
pub async fn overview(state: &AppState, signed_in: Extract<SignedIn>) -> ApiResult<Overview> {
    let (storage, user) = (state.registry.storage(), signed_in.0.user());
    Ok(Overview {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        store: storage.description().to_owned(),
        backup_problem: match user.is_admin {
            true => backup_status::problem(storage).await?,
            false => None,
        },
        is_held: user.is_admin && restore::is_held(&state.db).await?,
        paused: tokens::read_paused(storage, &user.id).await?.len() as i64,
    })
}
