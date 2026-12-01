//! The server facts of the home page.

use crate::AppState;
use crate::server::auth::SignedIn;

/// The server version and where it keeps the projects.
#[treat::schema]
pub struct Overview {
    pub version: String,
    /// Where the server keeps its projects, such as a directory or an S3 bucket.
    pub store: String,
}

#[treat::rpc]
pub fn overview(state: &AppState, _signed_in: treat::extract::Extract<SignedIn>) -> Overview {
    Overview {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        store: state.registry.storage().description().to_owned(),
    }
}
