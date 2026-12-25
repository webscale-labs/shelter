//! Diffs between trees, as jj computes and shows them.
//!
//! A commit's diff is `jj diff -r`: from the merge of its parents' trees
//! ([`merges::parent_tree`], which resolves what jj resolves) to its own tree. A comparison is
//! `jj diff --from --to`: from one commit's tree to the other's. Each changed file gets a unified
//! patch made from jj's line diff ([`hunks`], three lines of context) under a
//! `diff --git` header whose paths are quoted as Git quotes them; a conflicted side diffs as its
//! materialized text with jj's conflict markers, as `jj diff --git` shows it, and a file whose
//! new side is conflicted and that has a patch also gets the conflict's regions
//! ([`conflict_data`]) while they fit the diff's budget of conflict lines. Moves show as a
//! deletion and an addition: there is no copy detection.
//!
//! The work is bounded by [`Limits`]: a merge past the limits of [`merges`] is `too_complex`, a side whose content is over
//! [`Limits::max_diff_side_bytes`] is not read (the file is `too_large`), a patch stops growing
//! once it passes [`Limits::max_patch_bytes`], files past [`Limits::max_diff_files`] are only
//! counted, and a diff that is still running after three quarters of
//! [`Limits::revset_timeout`] ends there, `truncated`, rather than timing out.
//!
//! [`Snapshot::combined_diff`] is what ranges of commits changed: it starts where the commits left
//! the history they are compared with ([`combined_base_tree`]), not at the tip of that history.
//!
//! [`Snapshot::diff_stats`] only counts lines: the same diff without patches, file entries, or
//! conflict regions, for many commits and a comparison in one job under one such deadline.

use std::fmt::Write as _;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use bytes::Bytes;
use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::diff::ContentDiff;
use jj_lib::diff::DiffHunkKind;
use jj_lib::diff_presentation::unified::DiffLineType;
use jj_lib::matchers::EverythingMatcher;
use jj_lib::merge::Merge;
use jj_lib::merge::MergedTreeValue;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::store::Store;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Limits;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::conflicts::ConflictFileData;
use crate::server::repo::conflicts::conflict_data;
use crate::server::repo::files::diff_content;
use crate::server::repo::files::file_terms_size;
use crate::server::repo::files::is_binary;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::job;
use crate::server::repo::lines;
use crate::server::repo::merges;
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
    /// Bytes of all patches and conflicts together.
    max_bytes: usize,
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
            max_bytes: limits.max_diff_bytes,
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
#[treat::schema(module = "reads", rename = "FileChange", rename_all = "snake_case")]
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
    /// a patch over [`Limits::max_patch_bytes`], and one that [`Limits::max_diff_bytes`] has no room
    /// for.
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
#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    /// out of time, and `None` when it is too complex.
    pub compare: Option<TreeDiff>,
    /// The lines of each commit's diff, in the order asked; `None` for one that is too complex, and
    /// once out of time.
    pub commits: Vec<Option<LineCounts>>,
}

/// The commits `from..to`.
pub type CommitRange = (CommitId, CommitId);

impl Snapshot {
    /// What the commits of `ranges` (oldest first, at least one) changed together: the diff from
    /// [`combined_base_tree`] to the tree of the last range's end. Also gives the commit it starts
    /// from, `None` when that tree is not the tree of one commit.
    pub async fn combined_diff(
        &self,
        ranges: Vec<CommitRange>,
    ) -> ApiResult<(Option<CommitId>, TreeDiff)> {
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| {
            let limits = DiffLimits::new(&limits);
            async move {
                let (commit, base) = combined_base_tree(&repo, &ranges).await?;
                let (_, head) = ranges.last().expect("a combined diff has a range");
                let store = repo.store();
                let head = store.get_commit_async(head).await.map_err(backend_err)?;
                let diff = diff_trees(store, &base, &head.tree(), limits).await?;
                Ok((commit, diff))
            }
        })
        .await
    }

    /// The commit that [`Snapshot::combined_diff`] of `ranges` starts from. Merges nothing.
    pub async fn combined_base(&self, ranges: Vec<CommitRange>) -> ApiResult<Option<CommitId>> {
        let timeout = self.project.limits().revset_timeout;
        self.job(timeout, move |repo| async move {
            let joined = join(&ranges);
            let [range] = joined.as_slice() else {
                return Ok(None);
            };
            let bases = <[CommitId; 1]>::try_from(merge_bases(&repo, range)?);
            Ok(bases.ok().map(|[id]| id))
        })
        .await
    }

    /// The diff of `commit` against the merge of its parents, as `jj diff -r` shows it.
    pub async fn commit_diff(&self, commit: &CommitId) -> ApiResult<TreeDiff> {
        let commit = commit.clone();
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| {
            let limits = DiffLimits::new(&limits);
            async move {
                let commit = repo
                    .store()
                    .get_commit_async(&commit)
                    .await
                    .map_err(backend_err)?;
                let base = merges::parent_tree(repo.as_ref(), &commit)
                    .await
                    .map_err(backend_err)?;
                diff_trees(repo.store(), &base, &commit.tree(), limits).await
            }
        })
        .await
    }

    /// The diff from the tree of `from` to the tree of `to`, as `jj diff --from --to` shows it.
    pub async fn compare(&self, from: &CommitId, to: &CommitId) -> ApiResult<TreeDiff> {
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| {
            let limits = DiffLimits::new(&limits);
            async move {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                diff_trees(store, &from.tree(), &to.tree(), limits).await
            }
        })
        .await
    }

    /// The interdiff of two commits of one change, as `jj interdiff --from --to` shows it: from
    /// the tree of `from` rebased onto the parents of `to` (jj's `rebase_to_dest_parent`) to the
    /// tree of `to`. It is empty when `to` only rebased `from`.
    pub async fn interdiff(&self, from: &CommitId, to: &CommitId) -> ApiResult<TreeDiff> {
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| {
            let limits = DiffLimits::new(&limits);
            async move {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                let rebased = merges::rebase_to_dest_parent(repo.as_ref(), &from, &to)
                    .await
                    .map_err(backend_err)?;
                diff_trees(store, &rebased, &to.tree(), limits).await
            }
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
        let commits = commits.to_vec();
        let (from, to) = (from.clone(), to.clone());
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| {
            let limits = DiffLimits::stats(&limits);
            async move {
                let store = repo.store();
                let from = store.get_commit_async(&from).await.map_err(backend_err)?;
                let to = store.get_commit_async(&to).await.map_err(backend_err)?;
                let comparable = |diff: ApiResult<TreeDiff>| match diff {
                    Err(err) if merges::is_too_complex(&err) => Ok(None),
                    diff => diff.map(Some),
                };
                let compare = diff_trees(store, &from.tree(), &to.tree(), limits).await;
                let compare = comparable(compare)?;
                let mut counts = Vec::with_capacity(commits.len());
                for id in &commits {
                    if limits.out_of_time() {
                        break;
                    }
                    let commit = store.get_commit_async(id).await.map_err(backend_err)?;
                    let diff = match merges::parent_tree(repo.as_ref(), &commit).await {
                        Ok(base) => diff_trees(store, &base, &commit.tree(), limits).await,
                        Err(err) => Err(backend_err(err)),
                    };
                    let diff = comparable(diff)?;
                    if diff.as_ref().is_some_and(|diff| diff.truncated) {
                        break;
                    }
                    counts.push(diff.map(|diff| LineCounts {
                        additions: diff.additions,
                        deletions: diff.deletions,
                    }));
                }
                counts.resize(commits.len(), None);
                Ok(DiffStats {
                    compare,
                    commits: counts,
                })
            }
        })
        .await
    }
}

/// The tree that a combined diff of `ranges` (oldest first, at least one) starts from, and the
/// commit whose tree it is, when it is the tree of one.
///
/// A range `from..to` starts at the merge base of its ends, so what `from` gained since `to` left
/// its history is no change of the range. Several merge bases merge as the parents of a commit do.
/// With several ranges, what landed between them is no change of theirs either: the tree is the
/// start of the last range with the changes of the earlier ones undone, in conflict where they
/// overlap what landed between.
pub(in crate::server) async fn combined_base_tree(
    repo: &ReadonlyRepo,
    ranges: &[CommitRange],
) -> ApiResult<(Option<CommitId>, MergedTree)> {
    let joined = join(ranges);
    let (last, earlier) = joined.split_last().expect("a combined diff has a range");
    let (commit, tree) = merge_base_tree(repo, last).await?;
    if earlier.is_empty() {
        return Ok((commit, tree));
    }
    let mut removes = Vec::with_capacity(earlier.len());
    let mut adds = vec![(tree, "the last base".to_owned())];
    for range in earlier {
        let end = repo.store().get_commit_async(&range.1).await;
        let end = end.map_err(backend_err)?;
        removes.push((end.tree(), end.conflict_label()));
        let (_, start) = merge_base_tree(repo, range).await?;
        adds.push((start, "an earlier base".to_owned()));
    }
    let terms: Vec<_> = Merge::from_removes_adds(removes, adds)
        .into_iter()
        .collect();
    let merged = merges::merge_terms(repo, terms).await;
    Ok((None, merged.map_err(backend_err)?))
}

/// `ranges` with those joined that follow each other.
fn join(ranges: &[CommitRange]) -> Vec<CommitRange> {
    let mut joined: Vec<CommitRange> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        match joined.last_mut() {
            Some((_, end)) if end == from => *end = to.clone(),
            _ => joined.push((from.clone(), to.clone())),
        }
    }
    joined
}

/// The merge bases of the ends of a range.
fn merge_bases(repo: &ReadonlyRepo, (from, to): &CommitRange) -> ApiResult<Vec<CommitId>> {
    let index = repo.index();
    for id in [from, to] {
        // jj's index panics at an ID it doesn't have.
        if !index.has_id(id).map_err(jj_err)? {
            return Err(ApiError::not_found(
                "object_not_found",
                format!("commit {} not found", id.hex()),
            ));
        }
    }
    index
        .common_ancestors(std::slice::from_ref(from), std::slice::from_ref(to))
        .map_err(jj_err)
}

/// The tree of the merge base of the ends of a range, and the commit when there is only one.
async fn merge_base_tree(
    repo: &ReadonlyRepo,
    range: &CommitRange,
) -> ApiResult<(Option<CommitId>, MergedTree)> {
    let ids = merge_bases(repo, range)?;
    let mut commits = Vec::with_capacity(ids.len());
    for id in &ids {
        let commit = repo.store().get_commit_async(id).await;
        commits.push(commit.map_err(backend_err)?);
    }
    let tree = merges::merge_commit_trees(repo, &commits)
        .await
        .map_err(backend_err)?;
    let commit = <[CommitId; 1]>::try_from(ids).ok().map(|[id]| id);
    Ok((commit, tree))
}

/// The diff from `from` to `to`; with [`DiffLimits::patches`] off, only its counts.
async fn diff_trees(
    store: &Arc<Store>,
    from: &MergedTree,
    to: &MergedTree,
    limits: DiffLimits,
) -> ApiResult<TreeDiff> {
    job::count_reads(job::Reads::Diff);
    for tree in [from, to] {
        merges::check_width(tree).await.map_err(backend_err)?;
    }
    let mut stream = from.diff_stream(to, &EverythingMatcher);
    let mut diff = TreeDiff::default();
    let mut conflict_lines = limits.max_conflict_lines;
    let mut bytes_left = limits.max_bytes;
    while let Some(entry) = stream.next().await {
        job::check()?;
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
        let Some(mut file) = sides.diff(&limits, &mut conflict_lines).await? else {
            diff.truncated = true;
            return Ok(diff);
        };
        diff.additions += file.additions;
        diff.deletions += file.deletions;
        if limits.patches {
            let patch = file.patch.as_ref().map_or(0, String::len);
            let conflict = file.conflict.as_ref().map_or(0, ConflictFileData::bytes);
            match bytes_left.checked_sub(patch + conflict) {
                Some(left) => bytes_left = left,
                None => {
                    file.patch_too_large |= file.patch.take().is_some();
                    file.conflict = None;
                }
            }
            diff.files.push(file);
        }
    }
    Ok(diff)
}

/// Both sides of a changed path.
struct Sides<'a> {
    store: &'a Arc<Store>,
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
        let sides = async {
            let before = side(store, path, before, before_labels).await?;
            let after = side(store, path, after, after_labels).await?;
            if !before.binary && !after.binary {
                let project = ShelterBackend::of(store).project().map_err(backend_err)?;
                lines::Work::default().compare(
                    project.limits(),
                    &before.content,
                    &after.content,
                )?;
            }
            Ok((before, after))
        };
        let (before, after) = match sides.await {
            Err(err) if merges::is_too_complex(&err) => {
                diff.too_large = true;
                return Ok(Some(diff));
            }
            sides => sides?,
        };
        diff.binary = before.binary || after.binary;
        if !diff.binary {
            let counts = if limits.patches {
                let Some(patch) = patch(&diff.path, &before, &after, limits)? else {
                    return Ok(None);
                };
                diff.patch_too_large = patch.text.is_none();
                diff.patch = patch.text;
                patch.counts
            } else {
                line_counts(&before, &after)
            };
            diff.additions = counts.additions;
            diff.deletions = counts.deletions;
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

/// The side `value` at `path`, whose content (its file terms together) is within the limits.
async fn side(
    store: &Store,
    path: &RepoPath,
    value: MergedTreeValue,
    labels: &ConflictLabels,
) -> ApiResult<Side> {
    let (content, mode) = diff_content(store, path, value, labels).await?;
    Ok(Side {
        binary: is_binary(&content),
        content,
        mode,
    })
}

/// A stretch of changes with the lines around it.
#[derive(Debug, Default, PartialEq, Eq)]
struct Hunk<'a> {
    before: Range<usize>,
    after: Range<usize>,
    lines: Vec<(DiffLineType, &'a [u8])>,
}

impl<'a> Hunk<'a> {
    fn push(&mut self, kind: DiffLineType, line: &'a [u8]) {
        self.before.end += usize::from(kind != DiffLineType::Added);
        self.after.end += usize::from(kind != DiffLineType::Removed);
        self.lines.push((kind, line));
    }
}

fn split_lines(text: &[u8]) -> impl DoubleEndedIterator<Item = &[u8]> {
    text.split_inclusive(|&byte| byte == b'\n')
}

/// The changes from `before` to `after` with `context` lines around each: jj's
/// `unified_diff_hunks`, without the comparison of the words in changed lines, which a patch
/// doesn't show and which has no bound.
fn hunks<'a>(before: &'a [u8], after: &'a [u8], context: usize) -> Vec<Hunk<'a>> {
    let mut hunks = Vec::new();
    let mut hunk = Hunk::default();
    let diff = ContentDiff::by_line([before, after]);
    let mut parts = diff.hunks().peekable();
    while let Some(part) = parts.next() {
        let [old, new] = [part.contents[0], part.contents[1]];
        if part.kind == DiffHunkKind::Different {
            split_lines(old).for_each(|line| hunk.push(DiffLineType::Removed, line));
            split_lines(new).for_each(|line| hunk.push(DiffLineType::Added, line));
            continue;
        }
        let mut lines = split_lines(new).fuse();
        if !hunk.lines.is_empty() {
            for line in lines.by_ref().take(context) {
                hunk.push(DiffLineType::Context, line);
            }
        }
        let mut next: Vec<&[u8]> = match parts.peek() {
            Some(_) => lines.by_ref().rev().take(context).collect(),
            None => Vec::new(),
        };
        next.reverse();
        let skipped = lines.count();
        if skipped > 0 {
            let (before, after) = (hunk.before.end + skipped, hunk.after.end + skipped);
            let done = std::mem::replace(
                &mut hunk,
                Hunk {
                    before: before..before,
                    after: after..after,
                    lines: Vec::new(),
                },
            );
            if !done.lines.is_empty() {
                hunks.push(done);
            }
        }
        for line in next {
            hunk.push(DiffLineType::Context, line);
        }
    }
    if !hunk.lines.is_empty() {
        hunks.push(hunk);
    }
    hunks
}

/// The added and removed lines from `before` to `after`.
fn line_counts(before: &Side, after: &Side) -> LineCounts {
    let mut counts = LineCounts::default();
    let diff = ContentDiff::by_line([&before.content, &after.content]);
    for hunk in diff.hunks() {
        if hunk.kind == DiffHunkKind::Different {
            counts.deletions += split_lines(hunk.contents[0]).count();
            counts.additions += split_lines(hunk.contents[1]).count();
        }
    }
    counts
}

/// A file's unified patch and its line counts.
struct Patch {
    counts: LineCounts,
    /// `None` once the patch passed [`DiffLimits::max_patch_bytes`].
    text: Option<String>,
}

/// The patch of `path` from `before` to `after`. It stops growing, and is dropped, once it
/// passes [`DiffLimits::max_patch_bytes`]; the lines are still counted. `None` when the diff ran
/// out of time.
fn patch(path: &str, before: &Side, after: &Side, limits: &DiffLimits) -> ApiResult<Option<Patch>> {
    let mut counts = LineCounts::default();
    let mut text = Some(git_header(path, before.mode, after.mode));
    for hunk in &hunks(&before.content, &after.content, CONTEXT_LINES) {
        job::check()?;
        if limits.out_of_time() {
            return Ok(None);
        }
        if let Some(text) = &mut text {
            let _ = writeln!(
                text,
                "@@ -{} +{} @@",
                hunk_range(&hunk.before),
                hunk_range(&hunk.after)
            );
        }
        for (kind, line) in &hunk.lines {
            let prefix = match kind {
                DiffLineType::Context => ' ',
                DiffLineType::Removed => {
                    counts.deletions += 1;
                    '-'
                }
                DiffLineType::Added => {
                    counts.additions += 1;
                    '+'
                }
            };
            let Some(patch) = &mut text else {
                continue;
            };
            patch.push(prefix);
            patch.push_str(&String::from_utf8_lossy(line));
            if !line.ends_with(b"\n") {
                patch.push_str("\n\\ No newline at end of file\n");
            }
            if patch.len() > limits.max_patch_bytes {
                text = None;
            }
        }
    }
    Ok(Some(Patch { counts, text }))
}

/// The `diff --git` header of a path whose sides have the Git modes `before` and `after`.
fn git_header(path: &str, before: Option<&str>, after: Option<&str>) -> String {
    let old = quote_path("a/", path);
    let new = quote_path("b/", path);
    let mut header = format!("diff --git {old} {new}\n");
    match (before, after) {
        (None, Some(mode)) => {
            let _ = writeln!(header, "new file mode {mode}");
        }
        (Some(mode), None) => {
            let _ = writeln!(header, "deleted file mode {mode}");
        }
        (Some(old), Some(new)) if old != new => {
            let _ = write!(header, "old mode {old}\nnew mode {new}\n");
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
    let _ = write!(
        header,
        "--- {}\n+++ {}\n",
        label(old, before.is_some()),
        label(new, after.is_some())
    );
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
            byte if needs_quotes(byte) => {
                let _ = write!(quoted, "\\{byte:03o}");
            }
            byte => quoted.push(char::from(byte)),
        }
    }
    quoted.push('"');
    quoted
}

/// A hunk's line range in unified diff notation: `start,count`, where an empty range starts at
/// the line before it.
fn hunk_range(range: &Range<usize>) -> String {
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
    use bstr::BStr;
    use jj_lib::diff_presentation::LineCompareMode;
    use jj_lib::diff_presentation::unified::unified_diff_hunks;
    use jj_lib::merge::Diff;

    use super::git_header;
    use super::hunks;
    use super::quote_path;

    /// All pairs of short texts, with every context that matters.
    #[test]
    fn hunks_are_those_of_jj() {
        let mut texts = vec![String::new()];
        for _ in 0..4 {
            for at in 0..texts.len() {
                for line in ["a b\n", "a c\n", "\n"] {
                    texts.push(format!("{}{line}", texts[at]));
                }
            }
            texts.sort();
            texts.dedup();
        }
        let unfinished: Vec<String> = (texts.iter().step_by(7))
            .map(|text| format!("{text}a b"))
            .collect();
        texts.extend(unfinished);
        let pairs = (texts.iter()).flat_map(|old| texts.iter().map(move |new| (old, new)));
        for (before, after) in pairs {
            for context in [0, 1, 3] {
                let (old, new) = (BStr::new(before), BStr::new(after));
                let theirs =
                    unified_diff_hunks(Diff::new(old, new), context, LineCompareMode::Exact);
                let ours = hunks(before.as_bytes(), after.as_bytes(), context);
                assert_eq!(ours.len(), theirs.len(), "{before:?} {after:?}");
                for (ours, theirs) in ours.iter().zip(&theirs) {
                    assert_eq!(ours.before, theirs.left_line_range);
                    assert_eq!(ours.after, theirs.right_line_range);
                    let lines: Vec<_> = (theirs.lines.iter())
                        .map(|(kind, tokens)| {
                            let text: Vec<&[u8]> = tokens.iter().map(|(_, text)| *text).collect();
                            (*kind, text.concat())
                        })
                        .collect();
                    let ours: Vec<_> = (ours.lines.iter())
                        .map(|(kind, line)| (*kind, line.to_vec()))
                        .collect();
                    assert_eq!(ours, lines, "{before:?} {after:?}");
                }
            }
        }
    }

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
