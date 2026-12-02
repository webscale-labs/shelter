//! Diffs between trees, as jj computes and shows them.
//!
//! A commit's diff is `jj diff -r`: from the merge of its parents' trees
//! ([`merge_commit_trees`], which resolves what jj resolves) to its own tree. A comparison is
//! `jj diff --from --to`: from one commit's tree to the other's. Each changed file gets a unified
//! patch made from jj's line diff ([`unified_diff_hunks`], three lines of context); a conflicted
//! side diffs as its materialized text with jj's conflict markers, as `jj diff --git` shows it,
//! and a file whose new side is conflicted and that has a patch also gets the conflict's regions
//! ([`conflict_data`]). Moves show as a deletion and an addition: there is no copy detection yet.

use bstr::BStr;
use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_merge_result_to_bytes;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::diff_presentation::LineCompareMode;
use jj_lib::diff_presentation::file_content_for_diff;
use jj_lib::diff_presentation::unified::DiffLineType;
use jj_lib::diff_presentation::unified::unified_diff_hunks;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Diff;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::store::Store;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::conflicts::ConflictFileData;
use crate::server::repo::conflicts::conflict_data;
use crate::server::repo::files::stop_if_cancelled;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;

/// Lines of context around each change of a patch.
const CONTEXT_LINES: usize = 3;

/// How much of a diff to compute.
#[derive(Clone, Copy, Debug)]
pub struct DiffLimits {
    /// Changed files past this many are counted but get no entry.
    pub max_files: usize,
    /// A file's patch longer than this many bytes is dropped, keeping its line counts.
    pub max_patch_bytes: usize,
}

/// How a path changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

/// One changed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub change: Change,
    /// Either side is binary (a NUL byte in its first 8000 bytes); there is no patch.
    pub binary: bool,
    /// The new side is a conflict jj could not resolve.
    pub conflicted: bool,
    pub additions: usize,
    pub deletions: usize,
    /// The unified patch, with a `diff --git` header; `None` for a binary file or a patch over
    /// [`DiffLimits::max_patch_bytes`].
    pub patch: Option<String>,
    pub patch_too_large: bool,
    /// The conflict of the new side, for a conflicted file that has a patch.
    pub conflict: Option<ConflictFileData>,
}

/// The changed paths between two trees, in path order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeDiff {
    pub files: Vec<FileDiff>,
    /// Changed paths, also those past [`DiffLimits::max_files`].
    pub changed: usize,
}

impl Snapshot {
    /// The diff of `commit` against the merge of its parents, as `jj diff -r` shows it.
    pub async fn commit_diff(&self, commit: &CommitId, limits: DiffLimits) -> ApiResult<TreeDiff> {
        let repo = self.repo.repo.clone();
        let commit = commit.clone();
        job::run(
            &self.project,
            Some(self.project.limits().revset_timeout),
            move || {
                futures::executor::block_on(async {
                    let commit = repo
                        .store()
                        .get_commit_async(&commit)
                        .await
                        .map_err(backend_err)?;
                    let parents = commit.parents().await.map_err(backend_err)?;
                    let base = merge_commit_trees(repo.as_ref(), &parents)
                        .await
                        .map_err(backend_err)?;
                    diff_trees(repo.store(), &base, &commit.tree(), limits).await
                })
            },
        )
        .await
    }

    /// The diff from the tree of `from` to the tree of `to`, as `jj diff --from --to` shows it.
    pub async fn compare(
        &self,
        from: &CommitId,
        to: &CommitId,
        limits: DiffLimits,
    ) -> ApiResult<TreeDiff> {
        let repo = self.repo.repo.clone();
        let (from, to) = (from.clone(), to.clone());
        job::run(
            &self.project,
            Some(self.project.limits().revset_timeout),
            move || {
                futures::executor::block_on(async {
                    let store = repo.store();
                    let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                    let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                    diff_trees(store, &from.tree(), &to.tree(), limits).await
                })
            },
        )
        .await
    }
}

async fn diff_trees(
    store: &std::sync::Arc<Store>,
    from: &MergedTree,
    to: &MergedTree,
    limits: DiffLimits,
) -> ApiResult<TreeDiff> {
    let options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Diff,
        marker_len: None,
        merge: store.merge_options().clone(),
    };
    let mut stream = from.diff_stream(to, &EverythingMatcher);
    let mut files = Vec::new();
    let mut changed = 0;
    while let Some(entry) = stream.next().await {
        stop_if_cancelled()?;
        changed += 1;
        if files.len() == limits.max_files {
            continue;
        }
        let values = entry.values.map_err(backend_err)?;
        let path = entry.path;
        let conflicted = !values.after.is_resolved();
        let change = match (values.before.is_absent(), values.after.is_absent()) {
            (true, _) => Change::Added,
            (_, true) => Change::Deleted,
            _ => Change::Modified,
        };
        let before = materialize_tree_value(store, &path, values.before, from.labels())
            .await
            .map_err(backend_err)?;
        let after_value = conflicted.then(|| values.after.clone());
        let after = materialize_tree_value(store, &path, values.after, to.labels())
            .await
            .map_err(backend_err)?;
        let before = side(&path, before, &options).await?;
        let after = side(&path, after, &options).await?;
        let mut diff = file_diff(&path, change, conflicted, before, after, limits);
        if let Some(value) = after_value.filter(|_| diff.patch.is_some()) {
            diff.conflict = Some(conflict_data(store, &path, value, to.labels()).await?);
        }
        files.push(diff);
    }
    Ok(TreeDiff { files, changed })
}

/// One side of a file's diff: its text as jj diffs it, and whether it is binary.
struct Side {
    content: Vec<u8>,
    binary: bool,
    /// The Git mode, `None` for an absent side.
    mode: Option<&'static str>,
}

async fn side(
    path: &RepoPath,
    value: MaterializedTreeValue,
    options: &ConflictMaterializeOptions,
) -> ApiResult<Side> {
    let text = |content: Vec<u8>, mode| Side {
        content,
        binary: false,
        mode: Some(mode),
    };
    Ok(match value {
        MaterializedTreeValue::Absent => Side {
            content: Vec::new(),
            binary: false,
            mode: None,
        },
        MaterializedTreeValue::AccessDenied(err) => {
            return Err(ApiError::internal(format!("reading {path:?}: {err}")));
        }
        MaterializedTreeValue::File(mut file) => {
            let content = file_content_for_diff(path, &mut file, |content| content)
                .await
                .map_err(backend_err)?;
            Side {
                content: content.contents.into(),
                binary: content.is_binary,
                mode: Some(if file.executable { "100755" } else { "100644" }),
            }
        }
        MaterializedTreeValue::Symlink { target, .. } => text(target.into_bytes(), "120000"),
        MaterializedTreeValue::GitSubmodule(id) => {
            text(format!("Subproject commit {id}\n").into_bytes(), "160000")
        }
        MaterializedTreeValue::FileConflict(file) => {
            let content = materialize_merge_result_to_bytes(&file.contents, &file.labels, options);
            let mode = if file.executable == Some(true) {
                "100755"
            } else {
                "100644"
            };
            text(content.into(), mode)
        }
        MaterializedTreeValue::OtherConflict { id, labels } => {
            text(id.describe(&labels).into_bytes(), "100644")
        }
        MaterializedTreeValue::Tree(_) => {
            return Err(ApiError::internal(format!("tree in the diff at {path:?}")));
        }
    })
}

fn file_diff(
    path: &RepoPath,
    change: Change,
    conflicted: bool,
    before: Side,
    after: Side,
    limits: DiffLimits,
) -> FileDiff {
    let path = path.as_internal_file_string().to_owned();
    let mut diff = FileDiff {
        path,
        change,
        binary: before.binary || after.binary,
        conflicted,
        additions: 0,
        deletions: 0,
        patch: None,
        patch_too_large: false,
        conflict: None,
    };
    if diff.binary {
        return diff;
    }
    let hunks = unified_diff_hunks(
        Diff::new(BStr::new(&before.content), BStr::new(&after.content)),
        CONTEXT_LINES,
        LineCompareMode::Exact,
    );
    let mut patch = git_header(&diff.path, before.mode, after.mode);
    for hunk in &hunks {
        patch.push_str(&format!(
            "@@ -{} +{} @@\n",
            hunk_range(&hunk.left_line_range),
            hunk_range(&hunk.right_line_range)
        ));
        for (kind, tokens) in &hunk.lines {
            let (prefix, counter) = match kind {
                DiffLineType::Context => (' ', None),
                DiffLineType::Removed => ('-', Some(&mut diff.deletions)),
                DiffLineType::Added => ('+', Some(&mut diff.additions)),
            };
            if let Some(counter) = counter {
                *counter += 1;
            }
            let line: Vec<u8> = tokens
                .iter()
                .flat_map(|(_, bytes)| bytes.iter().copied())
                .collect();
            patch.push(prefix);
            patch.push_str(&String::from_utf8_lossy(&line));
            if !line.ends_with(b"\n") {
                patch.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    if patch.len() > limits.max_patch_bytes {
        diff.patch_too_large = true;
    } else {
        diff.patch = Some(patch);
    }
    diff
}

/// The `diff --git` header of a path whose sides have the Git modes `before` and `after`.
fn git_header(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    let mut header = format!("diff --git a/{path} b/{path}\n");
    match (before, after) {
        (None, Some(mode)) => header.push_str(&format!("new file mode {mode}\n")),
        (Some(mode), None) => header.push_str(&format!("deleted file mode {mode}\n")),
        (Some(old), Some(new)) if old != new => {
            header.push_str(&format!("old mode {old}\nnew mode {new}\n"));
        }
        _ => {}
    }
    let old = if before.is_some() {
        format!("a/{path}")
    } else {
        "/dev/null".to_owned()
    };
    let new = if after.is_some() {
        format!("b/{path}")
    } else {
        "/dev/null".to_owned()
    };
    header.push_str(&format!("--- {old}\n+++ {new}\n"));
    header
}

/// A hunk's line range in unified diff notation: `start,count`, where an empty range starts at
/// the line before it.
fn hunk_range(range: &std::ops::Range<usize>) -> String {
    let count = range.len();
    let start = if count == 0 {
        range.start
    } else {
        range.start + 1
    };
    format!("{start},{count}")
}
