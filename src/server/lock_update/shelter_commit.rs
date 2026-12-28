//! Commits of projects on this server, as `flake.lock` and Tack's lock file name them.

use std::collections::HashMap;
use std::sync::LazyLock;

use anyhow::{Context as _, ensure};
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store::RefTarget;
use parking_lot::Mutex;
use serde_json::{Map as JsonMap, Value as JsonValue};

use super::source_tree::{HASHES, Tree};
use crate::AppState;
use crate::server::flake_lock::{self, Declarations, FlakeFiles, FlakeSource, LockTree};
use crate::server::proposals::rows::project_id;
use crate::server::repo::snapshot::Snapshot;
use crate::server::typeid::ProjectId;

/// Most commits that are counted for a `revCount`.
const MAX_REV_COUNT_WALK: u64 = 100_000;
const MAX_REV_COUNT_CACHE: usize = 4096;

/// What a lock file has of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LockedCommit {
    pub rev: String,
    pub nar_hash: String,
    pub last_modified: i64,
    pub rev_count: Option<u64>,
}

/// The `revCount` of commits, which never changes, by project and commit.
static REV_COUNTS: LazyLock<Mutex<HashMap<(ProjectId, String), u64>>> =
    LazyLock::new(Default::default);

/// The number of commits in the history of `commit`; `None` if it is over [`MAX_REV_COUNT_WALK`], or
/// takes too long to count.
async fn rev_count(snapshot: &Snapshot, commit: &CommitId) -> anyhow::Result<Option<u64>> {
    let key = (project_id(snapshot.project()), commit.hex());
    if let Some(&count) = REV_COUNTS.lock().get(&key) {
        return Ok(Some(count));
    }
    let count = snapshot.rev_count(commit, MAX_REV_COUNT_WALK).await?;
    if let Some(count) = count {
        let mut counts = REV_COUNTS.lock();
        if counts.len() >= MAX_REV_COUNT_CACHE {
            counts.clear();
        }
        counts.insert(key, count);
    }
    Ok(count)
}

/// A commit of a Shelter project that lock files are to name.
pub(crate) struct ShelterCommit<'a> {
    snapshot: &'a Snapshot,
    id: CommitId,
    pub meta: LockedCommit,
}

impl<'a> ShelterCommit<'a> {
    /// Computes what a lock file has of the commit `id`.
    pub(crate) async fn at(snapshot: &'a Snapshot, id: CommitId) -> anyhow::Result<Self> {
        let commit = snapshot.commit(&id).await?;
        let _permit = HASHES.acquire().await?;
        let archive = snapshot.archive(&id, "src").await?;
        let spool = tempfile::tempfile_in(snapshot.project().storage.local_dir())?;
        let hash = move || Tree::from_tar_gz(&archive.bytes[..], spool)?.nar_hash();
        let nar_hash = tokio::task::spawn_blocking(hash)
            .await
            .context("NAR hashing task failed")??;
        let meta = LockedCommit {
            rev: id.hex(),
            nar_hash,
            last_modified: commit.committer.timestamp.timestamp.0.div_euclid(1000),
            rev_count: rev_count(snapshot, &id).await?,
        };
        Ok(Self { snapshot, id, meta })
    }

    /// Updates the input at `path` of the lock file `tree`, which is of this project, to the commit,
    /// with everything below it.
    ///
    /// `overrides` has the inputs of the `flake.nix` beside the lock file, and `landed` the bookmark
    /// that the commit is on, if that may not be the default one.
    pub(crate) async fn lock(
        &self,
        state: &AppState,
        tree: &mut LockTree,
        path: &[String],
        overrides: Option<&Declarations>,
        landed: Option<&str>,
    ) -> anyhow::Result<()> {
        let input = tree.input(path)?;
        let text = |name: &str| input.original.get(name).and_then(JsonValue::as_str);
        ensure!(
            text("rev").is_none(),
            "flake.nix names the commit of {:?} itself",
            path.join("/")
        );
        // Nix adds what it found to the reference that flake.nix has.
        let mut locked = match text("type") {
            Some("git") => input.original.clone(),
            _ => input.locked.clone(),
        };
        if text("ref").is_none() {
            let bookmark = landed.unwrap_or_else(|| self.snapshot.trunk());
            locked.insert("ref".into(), format!("refs/heads/{bookmark}").into());
        }
        set_locked(&mut locked, &self.meta);
        let dir = flake_lock::flake_dir(input.original, &state.auth_runtime.origin);
        let flake = if input.flake {
            let files = FlakeFiles::Commit(self.snapshot, &self.id);
            Some(FlakeSource::load(&files, &dir).await?)
        } else {
            None
        };
        tree.relock(path, locked, flake.as_ref(), overrides)
    }
}

/// Sets what an input of `flake.lock` has of its commit.
pub(super) fn set_locked(locked: &mut JsonMap<String, JsonValue>, meta: &LockedCommit) {
    locked.insert("rev".into(), meta.rev.clone().into());
    locked.insert("narHash".into(), meta.nar_hash.clone().into());
    locked.insert("lastModified".into(), meta.last_modified.into());
    // Nix refuses a count that is wrong, and does without one.
    let shallow = locked.get("shallow").and_then(JsonValue::as_bool) == Some(true);
    match meta.rev_count.filter(|_| !shallow) {
        Some(count) => locked.insert("revCount".into(), count.into()),
        None => locked.remove("revCount"),
    };
}

/// The inputs that the `flake.nix` in `text` declares; `None` if it can't be read without evaluating
/// it, so that the lock file has to tell what they follow.
pub(crate) async fn overrides(text: Option<&str>) -> Option<Declarations> {
    let text = text?.to_owned();
    flake_lock::background(move || flake_lock::declarations(&text))
        .await
        .ok()
}

/// The commit that the Git reference `name` of an input stands for: a tag, or a bookmark by its
/// full or its short name. Without one, it is the tip of the default bookmark.
pub(super) async fn newest_commit(
    snapshot: &Snapshot,
    name: Option<&str>,
) -> anyhow::Result<CommitId> {
    let Some(name) = name.filter(|name| !name.is_empty() && *name != "HEAD") else {
        return Ok(snapshot.resolve("trunk()").await?);
    };
    let refs = snapshot.refs();
    let (refs, name) = match name.strip_prefix("refs/tags/") {
        Some(tag) => (refs.tags, tag),
        None => (
            refs.bookmarks,
            name.strip_prefix("refs/heads/").unwrap_or(name),
        ),
    };
    let found = refs.into_iter().find(|found| found.name == name);
    let target = found
        .with_context(|| format!("there is no {name:?} any more"))?
        .target;
    RefTarget::as_normal(&target)
        .cloned()
        .with_context(|| format!("{name:?} has a conflict"))
}

#[cfg(test)]
pub(super) fn kept_rev_count(project: &ProjectId, commit: &str) -> Option<u64> {
    let key = (project.clone(), commit.to_owned());
    REV_COUNTS.lock().get(&key).copied()
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::pinning;
    use super::*;

    #[test]
    fn a_count_that_is_not_known_leaves_the_lock_file() {
        let lock = pinning("https://x.example", "a/b", &"1".repeat(40));
        let mut tree = LockTree::parse(&lock).unwrap();
        let mut locked = tree.input(&["api".to_owned()]).unwrap().locked.clone();
        assert!(locked.contains_key("revCount"));
        let meta = |rev_count| LockedCommit {
            rev: "2".repeat(40),
            nar_hash: "sha256-x".into(),
            last_modified: 5,
            rev_count,
        };
        set_locked(&mut locked, &meta(None));
        assert!(!locked.contains_key("revCount"));
        set_locked(&mut locked, &meta(Some(7)));
        assert_eq!(locked["revCount"], 7);
        locked.insert("shallow".into(), true.into());
        set_locked(&mut locked, &meta(Some(7)));
        assert!(!locked.contains_key("revCount"));
        let source = FlakeSource::default();
        tree.relock(&["api".to_owned()], locked, Some(&source), None)
            .unwrap();
        tree.text().unwrap();
    }
}
