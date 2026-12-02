//! Reads of a path in a commit: a directory listing or a file, with jj's merge semantics.
//!
//! A conflicted commit's tree is a merge of trees. A directory lists the union of its terms'
//! entries, each resolved as jj resolves it ([`Merge<Tree>::value`]: trivial merges resolve);
//! a name whose terms are all directories is a directory, any other unresolved name is a
//! conflict. A conflicted file reads as jj materializes it: its text with conflict markers.

use std::collections::BTreeSet;

use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_merge_result_to_bytes;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::job::JobError;
use crate::server::repo::snapshot::Snapshot;

/// What a directory entry or a path is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
    Symlink,
    Submodule,
    /// A conflict jj could not resolve: files with different contents or modes, or different
    /// kinds of entries.
    Conflict,
}

/// One entry of a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: EntryKind,
    pub executable: bool,
}

/// The contents of a path that is not a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileData {
    pub kind: EntryKind,
    pub executable: bool,
    /// Size of the whole content in bytes (of the materialized conflict for a conflict).
    pub size: usize,
    /// The content, at most the requested number of bytes.
    pub bytes: Vec<u8>,
    pub truncated: bool,
    pub symlink_target: Option<String>,
    pub submodule: Option<CommitId>,
}

/// A path of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathRead {
    Missing,
    /// The entries, directories first, each group sorted by name.
    Directory(Vec<DirEntry>),
    File(FileData),
}

impl Snapshot {
    /// Reads `path` in `commit`: its listing if it is a directory, else its content, of which
    /// at most `cap` bytes are kept (all of it for `None`).
    pub async fn read_path(
        &self,
        commit: &CommitId,
        path: &RepoPath,
        cap: Option<usize>,
    ) -> ApiResult<PathRead> {
        let repo = self.repo.repo.clone();
        let commit = commit.clone();
        let path = path.to_owned();
        job::run(&self.project, None, move || {
            futures::executor::block_on(async {
                let store = repo.store();
                let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
                let tree = commit.tree();
                let trees = tree.trees().await.map_err(backend_err)?;
                if let Some(dir) = trees.sub_tree_recursive(&path).await.map_err(backend_err)? {
                    return list(&dir).map(PathRead::Directory);
                }
                stop_if_cancelled()?;
                let value = tree.path_value(&path).await.map_err(backend_err)?;
                if value.is_absent() {
                    return Ok(PathRead::Missing);
                }
                let materialized = materialize_tree_value(store, &path, value, tree.labels())
                    .await
                    .map_err(backend_err)?;
                let file = match materialized {
                    MaterializedTreeValue::Absent => return Ok(PathRead::Missing),
                    MaterializedTreeValue::AccessDenied(err) => {
                        return Err(ApiError::internal(format!("reading {path:?}: {err}")));
                    }
                    MaterializedTreeValue::Tree(_) => {
                        return Err(ApiError::internal(format!(
                            "{path:?} is a tree that sub_tree_recursive missed"
                        )));
                    }
                    MaterializedTreeValue::File(mut file) => {
                        let bytes = file.read_all(&path).await.map_err(backend_err)?;
                        content(EntryKind::File, file.executable, bytes, cap)
                    }
                    MaterializedTreeValue::Symlink { target, .. } => FileData {
                        symlink_target: Some(target.clone()),
                        ..content(EntryKind::Symlink, false, target.into_bytes(), cap)
                    },
                    MaterializedTreeValue::GitSubmodule(id) => FileData {
                        submodule: Some(id),
                        ..content(EntryKind::Submodule, false, Vec::new(), cap)
                    },
                    MaterializedTreeValue::FileConflict(conflict) => {
                        let options = ConflictMaterializeOptions {
                            marker_style: ConflictMarkerStyle::Diff,
                            marker_len: None,
                            merge: store.merge_options().clone(),
                        };
                        let bytes = materialize_merge_result_to_bytes(
                            &conflict.contents,
                            &conflict.labels,
                            &options,
                        );
                        let executable = conflict.executable.unwrap_or(false);
                        content(EntryKind::Conflict, executable, bytes.into(), cap)
                    }
                    // Different kinds of entries (a file and a symlink, a file and a
                    // directory): there is no text to show.
                    MaterializedTreeValue::OtherConflict { .. } => {
                        content(EntryKind::Conflict, false, Vec::new(), cap)
                    }
                };
                Ok(PathRead::File(file))
            })
        })
        .await
    }
}

/// Stops the job's work once its deadline passed or its caller left.
pub(super) fn stop_if_cancelled() -> ApiResult<()> {
    job::check().map_err(|_| ApiError::from(JobError::TimedOut))
}

fn content(kind: EntryKind, executable: bool, mut bytes: Vec<u8>, cap: Option<usize>) -> FileData {
    let size = bytes.len();
    let truncated = cap.is_some_and(|cap| size > cap);
    if let Some(cap) = cap {
        bytes.truncate(cap);
    }
    FileData {
        kind,
        executable,
        size,
        bytes,
        truncated,
        symlink_target: None,
        submodule: None,
    }
}

/// The entries of the merged directory `dir`, directories first.
fn list(dir: &jj_lib::merge::Merge<jj_lib::tree::Tree>) -> ApiResult<Vec<DirEntry>> {
    let names: BTreeSet<_> = dir
        .iter()
        .flat_map(|tree| {
            tree.entries_non_recursive()
                .map(|entry| entry.name().to_owned())
        })
        .collect();
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        stop_if_cancelled()?;
        let value = dir.value(&name);
        let (kind, executable) = match value.as_resolved() {
            Some(None) => continue,
            Some(Some(TreeValue::Tree(_))) => (EntryKind::Directory, false),
            Some(Some(TreeValue::File { executable, .. })) => (EntryKind::File, *executable),
            Some(Some(TreeValue::Symlink(_))) => (EntryKind::Symlink, false),
            Some(Some(TreeValue::GitSubmodule(_))) => (EntryKind::Submodule, false),
            None if value.is_tree() => (EntryKind::Directory, false),
            None => (EntryKind::Conflict, false),
        };
        entries.push(DirEntry {
            name: name.as_internal_str().to_owned(),
            kind,
            executable,
        });
    }
    entries.sort_by_key(|entry| entry.kind != EntryKind::Directory);
    Ok(entries)
}
