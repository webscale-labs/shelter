//! The live stamp of each project: a reactive value that changes at each committed change to the
//! project's proposals or issues, or to the state of a proposal that one of them is linked with, so
//! that open proposal and issue pages render again. It also changes with each push, with what the
//! releases show of the wiki, and with the merge rules, which decide how a wiki page is edited. A
//! change in a subproject also changes the stamp of its parent, whose pages show the subproject's
//! proposals and the pages of the wiki.
//!
//! Each project counts by itself, so a stamp tells nothing about the activity in other projects,
//! which its reader may not be allowed to read.
//!
//! Shelter runs on SQLite with one process, so [`Live::touch`] invalidates the tag in this
//! process through [`treat::Cache::invalidate`]; there is no invalidation bus.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use shelter_proto::http::split_subproject_path;
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::error::ApiResult;

/// The tag of the live stamp of the project at `path`.
pub fn live_tag(path: &str) -> String {
    format!("live:{path}")
}

#[derive(Clone)]
pub struct Live(Arc<LiveInner>);

struct LiveInner {
    cache: OnceLock<treat::Cache>,
    /// The start time in ms: the stamp of a project before its first touch. A project is touched
    /// less than once per ms, so its stamps after a restart are new ones.
    seed: i64,
    /// The stamp of each touched project path.
    stamps: Mutex<HashMap<String, i64>>,
}

impl Live {
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        Self(Arc::new(LiveInner {
            cache: OnceLock::new(),
            seed,
            stamps: Mutex::default(),
        }))
    }

    /// Sets the cache whose tags [`Live::touch`] invalidates, once the app has started.
    pub fn set_cache(&self, cache: treat::Cache) {
        let _ = self.0.cache.set(cache);
    }

    /// The stamp of the project at `path`: the startup seed, raised by one at each touch.
    pub fn stamp(&self, path: &str) -> i64 {
        let stamps = self.0.stamps.lock().unwrap_or_else(|e| e.into_inner());
        stamps.get(path).copied().unwrap_or(self.0.seed)
    }

    /// Call after the commit of a change to the proposals or issues of the project at `path`, or
    /// to what they show of other projects. The parent of a subproject is touched with it.
    pub async fn touch(&self, path: &str) {
        let parent = split_subproject_path(path).map(|(parent, _)| parent);
        let touched = || [Some(path), parent].into_iter().flatten();
        {
            let mut stamps = self.0.stamps.lock().unwrap_or_else(|e| e.into_inner());
            for path in touched() {
                *stamps.entry(path.to_owned()).or_insert(self.0.seed) += 1;
            }
        }
        if let Some(cache) = self.0.cache.get() {
            cache.invalidate(touched().map(live_tag)).await;
        }
    }
}

impl Default for Live {
    fn default() -> Self {
        Self::new()
    }
}

/// The live stamp of the project at `path`; it changes at each change to its proposals, issues, or
/// wiki.
#[treat::rpc(browser, reactive, tags = [live_tag(path)])]
pub async fn project_live_stamp(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<i64> {
    access::readable(&state.db, &viewer.user().id, &path).await?;
    Ok(state.live.stamp(&path))
}
