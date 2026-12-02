//! Reads of a path in a commit: a directory listing or a file, with jj's merge semantics.
//!
//! A conflicted commit's tree is a merge of trees. A directory lists the union of its terms'
//! entries, each resolved as jj resolves it ([`Merge<Tree>::value`]: trivial merges resolve);
//! a name whose terms are all directories is a directory, any other unresolved name is a
//! conflict. A conflicted file reads as jj materializes it (`jj file show`): its text with
//! conflict markers, or for a conflict of different kinds of entries jj's description of them.
//!
//! Sizes come from the frame headers of the stored objects, so a read never decodes more of a
//! file than it keeps: a file over the requested cap is decoded only up to the cap, and a
//! conflict whose file terms together are over
//! [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes) is not
//! materialized at all.

use std::collections::BTreeSet;

use bytes::Bytes;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_merge_result_to_bytes;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::conflicts::resolve_file_executable;
use jj_lib::merge::MergedTreeValue;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::store::Store;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::job::JobError;
use crate::server::repo::snapshot::Snapshot;

/// Leading bytes of a file that are checked for a NUL byte, as Git does.
pub const BINARY_SNIFF_BYTES: usize = 8000;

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
    /// Size of the whole content in bytes: of the materialized conflict for a conflict, of its
    /// file terms together for a conflict that is `too_large`.
    pub size: u64,
    /// The content, at most the requested number of bytes.
    pub bytes: Bytes,
    /// `bytes` is not all of the content.
    pub truncated: bool,
    /// A conflict too large to materialize: `bytes` is empty.
    pub too_large: bool,
    /// A conflict of different kinds of entries (a file and a symlink, a file and a
    /// directory), or of symlinks or submodules: `bytes` is jj's description of its terms.
    pub kind_conflict: bool,
    pub symlink_target: Option<String>,
    pub submodule: Option<CommitId>,
}

impl FileData {
    /// The content `bytes`, of which at most `cap` bytes are kept.
    fn cut(kind: EntryKind, executable: bool, bytes: Bytes, cap: Option<usize>) -> Self {
        let size = bytes.len() as u64;
        let kept = cap.map_or(bytes.len(), |cap| bytes.len().min(cap));
        Self::head(kind, executable, bytes.slice(..kept), size)
    }

    /// The first bytes `head` of content of `size` bytes.
    fn head(kind: EntryKind, executable: bool, head: Bytes, size: u64) -> Self {
        Self {
            kind,
            executable,
            size,
            truncated: (head.len() as u64) < size,
            bytes: head,
            too_large: false,
            kind_conflict: false,
            symlink_target: None,
            submodule: None,
        }
    }
}

/// A path of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathRead {
    Missing,
    /// The entries, directories first, each group sorted by name; at most
    /// [`Limits::max_dir_entries`](crate::server::project::Limits::max_dir_entries) of the
    /// first names, `truncated` when there are more.
    Directory {
        entries: Vec<DirEntry>,
        truncated: bool,
    },
    File(FileData),
}

impl Snapshot {
    /// Reads `path` in `commit`: its listing if it is a directory, else its content, of which
    /// at most `cap` bytes are kept and decoded (all of it for `None`). Stops after
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn read_path(
        &self,
        commit: &CommitId,
        path: &RepoPath,
        cap: Option<usize>,
    ) -> ApiResult<PathRead> {
        let repo = self.repo.repo.clone();
        let commit = commit.clone();
        let path = path.to_owned();
        let limits = self.project.limits();
        let (max_entries, max_side) = (limits.max_dir_entries, limits.max_diff_side_bytes);
        job::run(&self.project, Some(limits.revset_timeout), move || {
            futures::executor::block_on(async {
                let store = repo.store();
                let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
                let tree = commit.tree();
                let trees = tree.trees().await.map_err(backend_err)?;
                if let Some(dir) = trees.sub_tree_recursive(&path).await.map_err(backend_err)? {
                    let (entries, truncated) = list(&dir, max_entries)?;
                    return Ok(PathRead::Directory { entries, truncated });
                }
                stop_if_cancelled()?;
                let value = tree.path_value(&path).await.map_err(backend_err)?;
                let file = match value.as_resolved() {
                    Some(None) => return Ok(PathRead::Missing),
                    Some(Some(TreeValue::File { id, executable, .. })) => {
                        let backend = ShelterBackend::of(store);
                        match cap {
                            Some(cap) => {
                                let (head, size) =
                                    backend.read_file_head(id, cap).await.map_err(backend_err)?;
                                FileData::head(EntryKind::File, *executable, head, size)
                            }
                            None => {
                                let bytes =
                                    backend.read_file_bytes(id).await.map_err(backend_err)?;
                                FileData::cut(EntryKind::File, *executable, bytes, None)
                            }
                        }
                    }
                    Some(Some(TreeValue::Symlink(id))) => {
                        let target = store.read_symlink(&path, id).await.map_err(backend_err)?;
                        FileData {
                            symlink_target: Some(target.clone()),
                            ..FileData::cut(EntryKind::Symlink, false, target.into(), cap)
                        }
                    }
                    Some(Some(TreeValue::GitSubmodule(id))) => FileData {
                        submodule: Some(id.clone()),
                        ..FileData::cut(EntryKind::Submodule, false, Bytes::new(), cap)
                    },
                    Some(Some(TreeValue::Tree(_))) => {
                        return Err(ApiError::internal(format!(
                            "{path:?} is a tree that sub_tree_recursive missed"
                        )));
                    }
                    None => {
                        let labels = tree.labels();
                        conflict(store, &path, value, labels, cap, max_side).await?
                    }
                };
                Ok(PathRead::File(file))
            })
        })
        .await
    }
}

/// The unresolved `value` at `path` as jj materializes it, of which at most `cap` bytes are
/// kept. A conflict of files over `max_side` bytes together is not materialized.
async fn conflict(
    store: &Store,
    path: &RepoPath,
    value: MergedTreeValue,
    labels: &ConflictLabels,
    cap: Option<usize>,
    max_side: u64,
) -> ApiResult<FileData> {
    let executable = value
        .to_executable_merge()
        .and_then(|bits| resolve_file_executable(&bits))
        .unwrap_or(false);
    if let Some(size) = file_terms_size(store, &value).await?
        && size > max_side
    {
        return Ok(FileData {
            too_large: true,
            ..FileData::head(EntryKind::Conflict, executable, Bytes::new(), size)
        });
    }
    match materialize_tree_value(store, path, value, labels)
        .await
        .map_err(backend_err)?
    {
        MaterializedTreeValue::FileConflict(conflict) => {
            let options = ConflictMaterializeOptions {
                marker_style: ConflictMarkerStyle::Diff,
                marker_len: None,
                merge: store.merge_options().clone(),
            };
            let bytes =
                materialize_merge_result_to_bytes(&conflict.contents, &conflict.labels, &options);
            let bytes = Bytes::from(Vec::from(bytes));
            Ok(FileData::cut(EntryKind::Conflict, executable, bytes, cap))
        }
        MaterializedTreeValue::OtherConflict { id, labels } => Ok(FileData {
            kind_conflict: true,
            ..FileData::cut(EntryKind::Conflict, false, id.describe(&labels).into(), cap)
        }),
        MaterializedTreeValue::AccessDenied(err) => {
            Err(ApiError::internal(format!("reading {path:?}: {err}")))
        }
        _ => Err(ApiError::internal(format!(
            "the conflict at {path:?} materialized as a resolved value"
        ))),
    }
}

/// The size of the file terms of the conflict `value` together, simplified as jj materializes
/// them, from their frame headers; `None` when a term is neither a file nor absent.
pub(super) async fn file_terms_size(
    store: &Store,
    value: &MergedTreeValue,
) -> ApiResult<Option<u64>> {
    let Some(ids) = value.to_file_merge() else {
        return Ok(None);
    };
    let backend = ShelterBackend::of(store);
    let mut size = 0u64;
    for id in ids.simplify().iter().flatten() {
        stop_if_cancelled()?;
        size = size.saturating_add(backend.file_size(id).await.map_err(backend_err)?);
    }
    Ok(Some(size))
}

/// Stops the job's work once its deadline passed or its caller left.
pub(super) fn stop_if_cancelled() -> ApiResult<()> {
    job::check().map_err(|_| ApiError::from(JobError::TimedOut))
}

/// `bytes` as text, or `None` for binary content: a NUL byte in its first
/// [`BINARY_SNIFF_BYTES`], or not UTF-8. A character cut off at the end of `cut` content (the
/// first bytes of a longer file) is dropped. Files, diffs and conflicts share this rule.
pub fn text(bytes: &[u8], cut: bool) -> Option<&str> {
    if bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if cut && err.error_len().is_none() => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

/// Whether `bytes` (all of a file, or its first bytes when `cut`) is binary; see [`text`].
pub fn is_binary(bytes: &[u8], cut: bool) -> bool {
    text(bytes, cut).is_none()
}

/// The entries of the merged directory `dir`, directories first: those of its first
/// `max_entries` names, and whether there are more.
fn list(
    dir: &jj_lib::merge::Merge<jj_lib::tree::Tree>,
    max_entries: usize,
) -> ApiResult<(Vec<DirEntry>, bool)> {
    let names: BTreeSet<_> = dir
        .iter()
        .flat_map(|tree| {
            tree.entries_non_recursive()
                .map(|entry| entry.name().to_owned())
        })
        .collect();
    let mut entries = Vec::with_capacity(names.len().min(max_entries));
    let mut truncated = false;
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
        if entries.len() == max_entries {
            truncated = true;
            break;
        }
        entries.push(DirEntry {
            name: name.as_internal_str().to_owned(),
            kind,
            executable,
        });
    }
    entries.sort_by_key(|entry| entry.kind != EntryKind::Directory);
    Ok((entries, truncated))
}
