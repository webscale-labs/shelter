//! Diffs between trees, as jj computes and shows them.
//!
//! A commit's diff is `jj diff -r`: from the merge of its parents' trees
//! ([`merge_commit_trees`], which resolves what jj resolves) to its own tree. A comparison is
//! `jj diff --from --to`: from one commit's tree to the other's. Each changed file gets a unified
//! patch made from jj's line diff ([`unified_diff_hunks`], three lines of context) under a
//! `diff --git` header whose paths are quoted as Git quotes them; a conflicted side diffs as its
//! materialized text with jj's conflict markers, as `jj diff --git` shows it, and a file whose
//! new side is conflicted and that has a patch also gets the conflict's regions
//! ([`conflict_data`]) while they fit the diff's budget of conflict lines. Moves show as a
//! deletion and an addition: there is no copy detection yet.
//!
//! The work is bounded by [`Limits`]: a side whose content is over
//! [`Limits::max_diff_side_bytes`] is not read (the file is `too_large`), a patch stops growing
//! once it passes [`Limits::max_patch_bytes`], files past [`Limits::max_diff_files`] are only
//! counted, and a diff that is still running after three quarters of
//! [`Limits::revset_timeout`] ends there, `truncated`, rather than timing out.
//!
//! [`Snapshot::diff_stats`] only counts lines: the same diff without patches, file entries, or
//! conflict regions, for many commits and a comparison in one job under one such deadline.

use std::time::Instant;

use bstr::BStr;
use bytes::Bytes;
use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_merge_result_to_bytes;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::diff_presentation::LineCompareMode;
use jj_lib::diff_presentation::unified::DiffLineType;
use jj_lib::diff_presentation::unified::unified_diff_hunks;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Diff;
use jj_lib::merge::MergedTreeValue;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::rewrite::rebase_to_dest_parent;
use jj_lib::store::Store;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Limits;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::conflicts::ConflictFileData;
use crate::server::repo::conflicts::conflict_data;
use crate::server::repo::files::file_terms_size;
use crate::server::repo::files::is_binary;
use crate::server::repo::files::stop_if_cancelled;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;

/// Lines of context around each change of a patch.
const CONTEXT_LINES: usize = 3;

/// How much of a diff to compute, from [`Limits`].
#[derive(Clone, Copy, Debug)]
struct DiffLimits {
    max_files: usize,
    max_patch_bytes: usize,
    max_side_bytes: u64,
    max_conflict_lines: usize,
    /// Build the files of the diff with their patches; without, only count paths and lines.
    patches: bool,
    /// When the diff stops, truncated, before its job times out.
    stop_at: Instant,
}

impl DiffLimits {
    /// The limits of a diff that starts now.
    fn new(limits: &Limits) -> Self {
        Self {
            max_files: limits.max_diff_files,
            max_patch_bytes: limits.max_patch_bytes,
            max_side_bytes: limits.max_diff_side_bytes,
            max_conflict_lines: limits.max_conflict_lines,
            patches: true,
            stop_at: Instant::now() + limits.revset_timeout * 3 / 4,
        }
    }

    /// The limits of line counts that start now: every path is counted, none is kept.
    fn stats(limits: &Limits) -> Self {
        Self {
            max_files: usize::MAX,
            patches: false,
            ..Self::new(limits)
        }
    }

    fn out_of_time(&self) -> bool {
        Instant::now() >= self.stop_at
    }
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
    /// Either side is binary (see [`is_binary`]); there is no patch.
    pub binary: bool,
    /// The new side is a conflict jj could not resolve.
    pub conflicted: bool,
    /// Added and removed lines; 0 for a `too_large` or binary file.
    pub additions: usize,
    pub deletions: usize,
    /// The unified patch, with a `diff --git` header; `None` for a binary or `too_large` file
    /// and a patch over [`Limits::max_patch_bytes`].
    pub patch: Option<String>,
    /// The patch was dropped for its length; the line counts are kept.
    pub patch_too_large: bool,
    /// A side's content is over [`Limits::max_diff_side_bytes`], so it was not read.
    pub too_large: bool,
    /// The conflict of the new side, for a conflicted file that has a patch, when its regions
    /// are complete and fit the diff's [`Limits::max_conflict_lines`].
    pub conflict: Option<ConflictFileData>,
}

/// The changed paths between two trees, in path order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeDiff {
    /// Empty for line counts ([`Snapshot::diff_stats`]).
    pub files: Vec<FileDiff>,
    /// Changed paths, also those past [`Limits::max_diff_files`].
    pub changed: usize,
    /// Added and removed lines of the paths that were diffed (those in `files`, or every
    /// changed path for line counts).
    pub additions: usize,
    pub deletions: usize,
    /// The diff ended before its last changed path, out of time: `changed` counts the paths
    /// up to there.
    pub truncated: bool,
}

/// Added and removed lines of a commit's diff.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LineCounts {
    pub additions: usize,
    pub deletions: usize,
}

/// Line counts of commits and of a comparison ([`Snapshot::diff_stats`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffStats {
    /// The comparison's changed paths and lines (`files` is empty); `truncated` when it ran
    /// out of time.
    pub compare: TreeDiff,
    /// The lines of each commit's diff, in the order asked; `None` once out of time.
    pub commits: Vec<Option<LineCounts>>,
}

impl Snapshot {
    /// The diff of `commit` against the merge of its parents, as `jj diff -r` shows it.
    pub async fn commit_diff(&self, commit: &CommitId) -> ApiResult<TreeDiff> {
        let repo = self.repo.repo.clone();
        let commit = commit.clone();
        let limits = self.project.limits().clone();
        job::run(&self.project, Some(limits.revset_timeout), move || {
            let limits = DiffLimits::new(&limits);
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
        })
        .await
    }

    /// The diff from the tree of `from` to the tree of `to`, as `jj diff --from --to` shows it.
    pub async fn compare(&self, from: &CommitId, to: &CommitId) -> ApiResult<TreeDiff> {
        let repo = self.repo.repo.clone();
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        job::run(&self.project, Some(limits.revset_timeout), move || {
            let limits = DiffLimits::new(&limits);
            futures::executor::block_on(async {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                diff_trees(store, &from.tree(), &to.tree(), limits).await
            })
        })
        .await
    }

    /// The interdiff of two commits of one change, as `jj interdiff --from --to` shows it: from
    /// the tree of `from` rebased onto the parents of `to` (jj's `rebase_to_dest_parent`) to the
    /// tree of `to`. It is empty when `to` only rebased `from`.
    pub async fn interdiff(&self, from: &CommitId, to: &CommitId) -> ApiResult<TreeDiff> {
        let repo = self.repo.repo.clone();
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        job::run(&self.project, Some(limits.revset_timeout), move || {
            let limits = DiffLimits::new(&limits);
            futures::executor::block_on(async {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                let rebased = rebase_to_dest_parent(repo.as_ref(), &[from], &to)
                    .await
                    .map_err(backend_err)?;
                diff_trees(store, &rebased, &to.tree(), limits).await
            })
        })
        .await
    }

    /// Line counts, without patches: of the comparison from the tree of `from` to the tree of
    /// `to` (`jj diff --from --to --stat`), then of each of `commits` against the merge of its
    /// parents (`jj diff -r --stat`). One job does all of it under one deadline (three quarters
    /// of [`Limits::revset_timeout`]); what it does not reach is truncated or `None`.
    pub async fn diff_stats(
        &self,
        commits: &[CommitId],
        from: &CommitId,
        to: &CommitId,
    ) -> ApiResult<DiffStats> {
        let repo = self.repo.repo.clone();
        let commits = commits.to_vec();
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        job::run(&self.project, Some(limits.revset_timeout), move || {
            let limits = DiffLimits::stats(&limits);
            futures::executor::block_on(async {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                let compare = diff_trees(store, &from.tree(), &to.tree(), limits).await?;
                let mut counts = Vec::with_capacity(commits.len());
                for id in &commits {
                    if limits.out_of_time() {
                        break;
                    }
                    let commit = store.get_commit_async(id).await.map_err(backend_err)?;
                    let parents = commit.parents().await.map_err(backend_err)?;
                    let base = merge_commit_trees(repo.as_ref(), &parents)
                        .await
                        .map_err(backend_err)?;
                    let diff = diff_trees(store, &base, &commit.tree(), limits).await?;
                    if diff.truncated {
                        break;
                    }
                    counts.push(Some(LineCounts {
                        additions: diff.additions,
                        deletions: diff.deletions,
                    }));
                }
                counts.resize(commits.len(), None);
                Ok(DiffStats {
                    compare,
                    commits: counts,
                })
            })
        })
        .await
    }
}

/// The diff from `from` to `to`; with [`DiffLimits::patches`] off, only its counts.
async fn diff_trees(
    store: &std::sync::Arc<Store>,
    from: &MergedTree,
    to: &MergedTree,
    limits: DiffLimits,
) -> ApiResult<TreeDiff> {
    let mut stream = from.diff_stream(to, &EverythingMatcher);
    let mut diff = TreeDiff {
        files: Vec::new(),
        changed: 0,
        additions: 0,
        deletions: 0,
        truncated: false,
    };
    let mut conflict_lines = limits.max_conflict_lines;
    while let Some(entry) = stream.next().await {
        stop_if_cancelled()?;
        if limits.out_of_time() {
            diff.truncated = true;
            return Ok(diff);
        }
        diff.changed += 1;
        if diff.files.len() == limits.max_files {
            continue;
        }
        let values = entry.values.map_err(backend_err)?;
        let sides = Sides {
            store,
            path: &entry.path,
            before: values.before,
            after: values.after,
            before_labels: from.labels(),
            after_labels: to.labels(),
        };
        let Some(file) = sides.diff(&limits, &mut conflict_lines).await? else {
            diff.truncated = true;
            return Ok(diff);
        };
        diff.additions += file.additions;
        diff.deletions += file.deletions;
        if limits.patches {
            diff.files.push(file);
        }
    }
    Ok(diff)
}

/// Both sides of a changed path.
struct Sides<'a> {
    store: &'a std::sync::Arc<Store>,
    path: &'a RepoPath,
    before: MergedTreeValue,
    after: MergedTreeValue,
    before_labels: &'a ConflictLabels,
    after_labels: &'a ConflictLabels,
}

impl Sides<'_> {
    /// The diff of the path; `None` when it ran out of time. A conflict's regions take their
    /// lines from `conflict_lines`.
    async fn diff(
        self,
        limits: &DiffLimits,
        conflict_lines: &mut usize,
    ) -> ApiResult<Option<FileDiff>> {
        let Self {
            store,
            path,
            before,
            after,
            before_labels,
            after_labels,
        } = self;
        let conflicted = !after.is_resolved();
        let change = match (before.is_absent(), after.is_absent()) {
            (true, _) => Change::Added,
            (_, true) => Change::Deleted,
            _ => Change::Modified,
        };
        let mut diff = FileDiff {
            // Line counts never show the path.
            path: if limits.patches {
                path.as_internal_file_string().to_owned()
            } else {
                String::new()
            },
            change,
            binary: false,
            conflicted,
            additions: 0,
            deletions: 0,
            patch: None,
            patch_too_large: false,
            too_large: false,
            conflict: None,
        };
        for value in [&before, &after] {
            if file_terms_size(store, value).await?.unwrap_or(0) > limits.max_side_bytes {
                diff.too_large = true;
                return Ok(Some(diff));
            }
        }
        let after_value = conflicted.then(|| after.clone());
        let before = side(store, path, before, before_labels).await?;
        let after = side(store, path, after, after_labels).await?;
        diff.binary = before.binary || after.binary;
        if !diff.binary && !patch(&mut diff, &before, &after, limits)? {
            return Ok(None);
        }
        if let Some(value) = after_value.filter(|_| diff.patch.is_some()) {
            let data = conflict_data(
                store,
                path,
                value,
                after_labels,
                *conflict_lines,
                limits.max_side_bytes,
            )
            .await?;
            if !data.truncated {
                *conflict_lines -= data.line_count();
                diff.conflict = Some(data);
            }
        }
        Ok(Some(diff))
    }
}

/// One side of a file's diff: its text as jj diffs it, and whether it is binary.
struct Side {
    content: Bytes,
    binary: bool,
    /// The Git mode, `None` for an absent side.
    mode: Option<&'static str>,
}

impl Side {
    fn text(content: impl Into<Bytes>, mode: &'static str) -> Self {
        Self {
            content: content.into(),
            binary: false,
            mode: Some(mode),
        }
    }
}

/// The side `value` at `path`, whose content (its file terms together) is within the limits.
async fn side(
    store: &Store,
    path: &RepoPath,
    value: MergedTreeValue,
    labels: &ConflictLabels,
) -> ApiResult<Side> {
    if let Some(Some(TreeValue::File { id, executable, .. })) = value.as_resolved() {
        let content = ShelterBackend::of(store)
            .read_file_bytes(id)
            .await
            .map_err(backend_err)?;
        return Ok(Side {
            binary: is_binary(&content, false),
            content,
            mode: Some(if *executable { "100755" } else { "100644" }),
        });
    }
    let materialized = materialize_tree_value(store, path, value, labels)
        .await
        .map_err(backend_err)?;
    Ok(match materialized {
        MaterializedTreeValue::Absent => Side {
            content: Bytes::new(),
            binary: false,
            mode: None,
        },
        MaterializedTreeValue::AccessDenied(err) => {
            return Err(ApiError::internal(format!("reading {path:?}: {err}")));
        }
        MaterializedTreeValue::Symlink { target, .. } => Side::text(target, "120000"),
        MaterializedTreeValue::GitSubmodule(id) => {
            Side::text(format!("Subproject commit {id}\n"), "160000")
        }
        MaterializedTreeValue::FileConflict(file) => {
            let options = ConflictMaterializeOptions {
                marker_style: ConflictMarkerStyle::Diff,
                marker_len: None,
                merge: store.merge_options().clone(),
            };
            let content = materialize_merge_result_to_bytes(&file.contents, &file.labels, &options);
            let mode = if file.executable == Some(true) {
                "100755"
            } else {
                "100644"
            };
            Side {
                binary: is_binary(&content, false),
                content: Vec::from(content).into(),
                mode: Some(mode),
            }
        }
        MaterializedTreeValue::OtherConflict { id, labels } => {
            Side::text(id.describe(&labels), "100644")
        }
        MaterializedTreeValue::File(_) | MaterializedTreeValue::Tree(_) => {
            return Err(ApiError::internal(format!(
                "unexpected tree value in the diff at {path:?}"
            )));
        }
    })
}

/// Fills in the patch and line counts of `diff`. The patch stops growing, and is dropped, once
/// it passes [`DiffLimits::max_patch_bytes`]; the lines are still counted. Without
/// [`DiffLimits::patches`], only the lines are counted. Returns `false` when the diff ran out
/// of time.
fn patch(diff: &mut FileDiff, before: &Side, after: &Side, limits: &DiffLimits) -> ApiResult<bool> {
    let context = if limits.patches { CONTEXT_LINES } else { 0 };
    let hunks = unified_diff_hunks(
        Diff::new(BStr::new(&before.content), BStr::new(&after.content)),
        context,
        LineCompareMode::Exact,
    );
    let mut patch = limits
        .patches
        .then(|| git_header(&diff.path, before.mode, after.mode));
    for hunk in &hunks {
        stop_if_cancelled()?;
        if limits.out_of_time() {
            return Ok(false);
        }
        if let Some(text) = &mut patch {
            text.push_str(&format!(
                "@@ -{} +{} @@\n",
                hunk_range(&hunk.left_line_range),
                hunk_range(&hunk.right_line_range)
            ));
        }
        for (kind, tokens) in &hunk.lines {
            let prefix = match kind {
                DiffLineType::Context => ' ',
                DiffLineType::Removed => {
                    diff.deletions += 1;
                    '-'
                }
                DiffLineType::Added => {
                    diff.additions += 1;
                    '+'
                }
            };
            let Some(text) = &mut patch else {
                continue;
            };
            text.push(prefix);
            let mut ends_with_newline = false;
            for (_, bytes) in tokens {
                text.push_str(&String::from_utf8_lossy(bytes));
                if !bytes.is_empty() {
                    ends_with_newline = bytes.ends_with(b"\n");
                }
            }
            if !ends_with_newline {
                text.push_str("\n\\ No newline at end of file\n");
            }
            if text.len() > limits.max_patch_bytes {
                patch = None;
                diff.patch_too_large = true;
            }
        }
    }
    diff.patch = patch;
    Ok(true)
}

/// The `diff --git` header of a path whose sides have the Git modes `before` and `after`.
fn git_header(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    let old = quote_path("a/", path);
    let new = quote_path("b/", path);
    let mut header = format!("diff --git {old} {new}\n");
    match (before, after) {
        (None, Some(mode)) => header.push_str(&format!("new file mode {mode}\n")),
        (Some(mode), None) => header.push_str(&format!("deleted file mode {mode}\n")),
        (Some(old), Some(new)) if old != new => {
            header.push_str(&format!("old mode {old}\nnew mode {new}\n"));
        }
        _ => {}
    }
    let label = |name: String, present: bool| {
        if !present {
            return "/dev/null".to_owned();
        }
        // Git ends a name with a space with a tab, so that the space is not taken for trailing
        // whitespace.
        if name.contains(' ') {
            name + "\t"
        } else {
            name
        }
    };
    header.push_str(&format!(
        "--- {}\n+++ {}\n",
        label(old, before.is_some()),
        label(new, after.is_some())
    ));
    header
}

/// `prefix` and `path` as Git writes a path in a patch (`quote_c_style` with `core.quotePath`):
/// as is, or in double quotes with C escapes when it holds a double quote, a backslash, a
/// control character, or a byte outside ASCII (in octal).
fn quote_path(prefix: &str, path: &str) -> String {
    let needs_quotes = |byte: u8| byte < 0x20 || byte >= 0x7f || byte == b'"' || byte == b'\\';
    if !path.bytes().any(needs_quotes) {
        return format!("{prefix}{path}");
    }
    let mut quoted = format!("\"{prefix}");
    for byte in path.bytes() {
        match byte {
            b'\x07' => quoted.push_str("\\a"),
            b'\x08' => quoted.push_str("\\b"),
            b'\t' => quoted.push_str("\\t"),
            b'\n' => quoted.push_str("\\n"),
            b'\x0b' => quoted.push_str("\\v"),
            b'\x0c' => quoted.push_str("\\f"),
            b'\r' => quoted.push_str("\\r"),
            b'"' => quoted.push_str("\\\""),
            b'\\' => quoted.push_str("\\\\"),
            byte if needs_quotes(byte) => quoted.push_str(&format!("\\{byte:03o}")),
            byte => quoted.push(char::from(byte)),
        }
    }
    quoted.push('"');
    quoted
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

#[cfg(test)]
mod tests {
    use super::git_header;
    use super::quote_path;

    #[test]
    fn paths_are_quoted_as_git_quotes_them() {
        assert_eq!(quote_path("a/", "src/main.rs"), "a/src/main.rs");
        assert_eq!(quote_path("a/", "with space"), "a/with space");
        assert_eq!(quote_path("b/", "x\ny"), "\"b/x\\ny\"");
        assert_eq!(quote_path("a/", "say \"hi\""), "\"a/say \\\"hi\\\"\"");
        assert_eq!(quote_path("a/", "back\\slash\t"), "\"a/back\\\\slash\\t\"");
        assert_eq!(
            quote_path("a/", "caf\u{e9}\x7f\x01"),
            "\"a/caf\\303\\251\\177\\001\""
        );
        // A crafted name cannot start a second file of the patch.
        let header = git_header("x\ndiff --git a/y b/y", Some("100644"), None);
        assert_eq!(
            header,
            "diff --git \"a/x\\ndiff --git a/y b/y\" \"b/x\\ndiff --git a/y b/y\"\n\
             deleted file mode 100644\n\
             --- \"a/x\\ndiff --git a/y b/y\"\t\n\
             +++ /dev/null\n"
        );
        assert_eq!(
            git_header("a b", None, Some("100644")),
            "diff --git a/a b b/a b\nnew file mode 100644\n--- /dev/null\n+++ b/a b\t\n"
        );
    }
}
