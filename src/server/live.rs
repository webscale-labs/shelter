//! The live stamp of each project: a reactive value that changes at each committed change to the
//! project's proposals or issues, or to the state of a proposal that one of them is linked with, so
//! that open proposal and issue pages render again.
//!
//! Shelter runs on SQLite with one process, so [`Live::touch`] invalidates the tag in this
//! process through [`treat::Cache::invalidate`]; there is no invalidation bus.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use treat::extract::Extract;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::projects;

/// The tag of the live stamp of the project at `path`.
pub fn live_tag(path: &str) -> String {
    format!("live:{path}")
}

#[derive(Clone)]
pub struct Live(Arc<LiveInner>);

struct LiveInner {
    cache: OnceLock<treat::Cache>,
    /// The last stamp handed out; seeded with the start time in ms, so a restart never reuses a
    /// value.
    next: AtomicI64,
    /// The last stamp of each project path.
    stamps: Mutex<HashMap<String, i64>>,
}

impl Live {
    pub fn new() -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as i64);
        Self(Arc::new(LiveInner {
            cache: OnceLock::new(),
            next: AtomicI64::new(now),
            stamps: Mutex::default(),
        }))
    }

    /// Sets the cache whose tags [`Live::touch`] invalidates, once the app has started.
    pub fn set_cache(&self, cache: treat::Cache) {
        let _ = self.0.cache.set(cache);
    }

    /// The stamp of the project at `path`: its last touch, or the startup seed.
    pub fn stamp(&self, path: &str) -> i64 {
        let stamps = self.0.stamps.lock().unwrap_or_else(|e| e.into_inner());
        stamps
            .get(path)
            .copied()
            .unwrap_or_else(|| self.0.next.load(Ordering::Relaxed))
    }

    /// Call after the commit of a change to the proposals or issues of the project at `path`, or
    /// to what they show of other projects.
    pub async fn touch(&self, path: &str) {
        let value = self.0.next.fetch_add(1, Ordering::Relaxed) + 1;
        (self.0.stamps.lock().unwrap_or_else(|e| e.into_inner())).insert(path.to_owned(), value);
        if let Some(cache) = self.0.cache.get() {
            cache.invalidate([live_tag(path)]).await;
        }
    }
}

impl Default for Live {
    fn default() -> Self {
        Self::new()
    }
}

/// The live stamp of the project at `path`; it changes at each change to its proposals or issues.
#[treat::rpc(browser, reactive, tags = [live_tag(path)])]
pub async fn project_live_stamp(
    state: &AppState,
    _viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<i64> {
    projects::find_by_path(&state.db, &path)
        .await?
        .ok_or_else(|| ApiError::project_not_found(&path))?;
    Ok(state.live.stamp(&path))
}
