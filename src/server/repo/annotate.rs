//! Line origins and line maps of a file, for diff comment threads
//! ([`crate::server::proposals::threads`]).
//!
//! - [`Snapshot::file_texts`]: the text of a path on either side of a commit's diff, as the diff
//!   shows it: the `new` side is the commit's tree, the `old` side the merge of its parents' trees
//!   ([`merges::parent_tree`]), and too large where that is too complex. A conflicted side is materialized with jj's diff-style markers, a
//!   symlink is its target, an absent path is empty. A side whose file terms are over
//!   [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes) is not
//!   read ([`FileText::TooLarge`]).
//! - [`Snapshot::line_origin`]: blame (`jj file annotate`, [`FileAnnotator`]) of one line of a
//!   commit within `base..commit`: the commit of that range that last changed the line, and the
//!   line's number there, or `None` when no commit of the range touched it. Every version of the
//!   file that blame would read (the commits of the range that touched the path, their parents)
//!   is checked against `max_diff_side_bytes` first; when one is over, there is no blame and the
//!   result is `None`. A symlink or submodule is not a regular file, whose history jj's
//!   annotation reads as empty: its one text is attributed to the newest commit of the range that
//!   touched the path.
//! - [`Snapshot::map_lines`]: where lines of one text are in another, by jj's line diff
//!   ([`map_line`]), in one job.
//!
//! Lines are 0-based here; the API numbers them from 1.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bytes::Bytes;
use futures::StreamExt as _;
use jj_lib::annotate::FileAnnotator;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::diff::ContentDiff;
use jj_lib::diff::DiffHunkKind;
use jj_lib::fileset::FilesetExpression;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::store::Store;

use crate::server::enums::DiffSide;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::files::diff_content;
use crate::server::repo::files::file_terms_size;
use crate::server::repo::files::is_binary;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::lines;
use crate::server::repo::merges;
use crate::server::repo::merges::TooComplex;
use crate::server::repo::snapshot::Snapshot;

/// A path on one side of a commit's diff.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct TextRead {
    pub commit: CommitId,
    pub side: DiffSide,
    pub path: RepoPathBuf,
}

/// The content of a path on one side of a commit's diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileText {
    /// The text; empty for a path absent on that side.
    Text(Bytes),
    /// Binary content (see [`is_binary`]): it has no lines.
    Binary,
    /// Over [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes),
    /// or on a side that is too complex to merge ([`merges`]), so it was not read.
    TooLarge,
}

impl FileText {
    fn size(&self) -> u64 {
        match self {
            Self::Text(text) => text.len() as u64,
            Self::Binary | Self::TooLarge => 0,
        }
    }
}

/// Line `line` of the text of `from`, to map to the text of `to`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct LineQuery {
    pub from: TextRead,
    pub to: TextRead,
    pub line: usize,
}

/// Where a [`LineQuery`]'s line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mapped {
    /// At this 0-based line of `to`.
    Line(usize),
    /// Changed or removed.
    Gone,
    /// A side is binary or too large to read, or their lines are too complex to compare.
    Unreadable,
}

impl Snapshot {
    /// The texts of `reads`, in order, read in one job under
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn file_texts(&self, reads: Vec<TextRead>) -> ApiResult<Vec<FileText>> {
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| async move {
            let mut texts = Vec::with_capacity(reads.len());
            for read in reads {
                job::check()?;
                texts.push(read_text(&repo, &read, limits.max_diff_side_bytes).await?);
            }
            Ok(texts)
        })
        .await
    }

    /// Maps the lines of `queries`, in order, in one job under
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout). The job keeps
    /// the texts it read while they total at most `cache_bytes`, and reads the others again
    /// when another query needs them.
    pub async fn map_lines(
        &self,
        queries: Vec<LineQuery>,
        cache_bytes: u64,
    ) -> ApiResult<Vec<Mapped>> {
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| async move {
            let max_side = limits.max_diff_side_bytes;
            let mut cache: HashMap<TextRead, FileText> = HashMap::new();
            let mut cached = 0u64;
            let mut mapped = Vec::with_capacity(queries.len());
            for query in queries {
                job::check()?;
                let mut texts = Vec::with_capacity(2);
                for read in [&query.from, &query.to] {
                    let text = match cache.get(read) {
                        Some(text) => text.clone(),
                        None => {
                            let text = read_text(&repo, read, max_side).await?;
                            if cached + text.size() <= cache_bytes {
                                cached += text.size();
                                cache.insert(read.clone(), text.clone());
                            }
                            text
                        }
                    };
                    texts.push(text);
                }
                job::check()?;
                mapped.push(match (&texts[0], &texts[1]) {
                    (FileText::Text(from), FileText::Text(to)) => {
                        match lines::Work::default().compare(&limits, from, to) {
                            Ok(()) => {
                                map_line(from, to, query.line).map_or(Mapped::Gone, Mapped::Line)
                            }
                            Err(_) => Mapped::Unreadable,
                        }
                    }
                    _ => Mapped::Unreadable,
                });
            }
            Ok(mapped)
        })
        .await
    }

    /// The commit of `base..commit` that last changed line `line` of `text`, the content of
    /// `path` in `commit`, and the line's number in that commit; `None` when no commit of the
    /// range changed it (it comes from `base` or another ancestor outside the range), or when a
    /// version of the file blame would read is over
    /// [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes) (see
    /// the module documentation). Runs as a job under
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn line_origin(
        &self,
        base: &CommitId,
        commit: &CommitId,
        path: &RepoPath,
        text: Bytes,
        line: usize,
    ) -> ApiResult<Option<(CommitId, usize)>> {
        let (base, commit, path) = (base.clone(), commit.clone(), path.to_owned());
        let limits = self.project.limits().clone();
        self.job(limits.revset_timeout, move |repo| async move {
            let store = repo.store();
            let domain = ResolvedRevsetExpression::commits(vec![base])
                .range(&ResolvedRevsetExpression::commits(vec![commit.clone()]));
            // The commits of the range that touched the path, newest first: the ones blame
            // visits besides `commit`.
            let complex = Arc::new(AtomicBool::new(false));
            let touching = domain.intersection(&merges::changes_noting_complex(
                &repo,
                FilesetExpression::file_path(path.clone()),
                complex.clone(),
            ));
            let evaluated = touching.evaluate(repo.as_ref())?;
            let mut touched = Vec::new();
            let mut stream = evaluated.stream();
            while let Some(id) = stream.next().await {
                job::check()?;
                touched.push(id?);
            }
            drop(stream);
            if complex.load(Ordering::Relaxed) {
                return Ok(None);
            }

            let head = store.get_commit_async(&commit).await.map_err(backend_err)?;
            let value = head.tree().path_value(&path).await.map_err(backend_err)?;
            if matches!(
                value.as_resolved(),
                Some(Some(TreeValue::Symlink(_) | TreeValue::GitSubmodule(_)))
            ) {
                return Ok(touched.into_iter().next().map(|origin| (origin, line)));
            }

            // Every pair of versions that blame compares: a commit with the nearest ones below it
            // that touched the path or are outside the range, which needn't be its parents.
            job::stop_counting();
            let visited = ResolvedRevsetExpression::commits(
                std::iter::once(&commit).chain(&touched).cloned().collect(),
            );
            let visited = visited.evaluate(repo.as_ref())?;
            let mut graph = visited.stream_graph();
            let mut merged = 0u64;
            while let Some(node) = graph.next().await {
                let (id, edges) = node?;
                let visited = store.get_commit_async(&id).await.map_err(backend_err)?;
                let value = visited
                    .tree()
                    .path_value(&path)
                    .await
                    .map_err(backend_err)?;
                let mut own = None;
                for edge in &edges {
                    job::check()?;
                    let below = store
                        .get_commit_async(&edge.target)
                        .await
                        .map_err(backend_err)?;
                    let of_below = below.tree().path_value(&path).await.map_err(backend_err)?;
                    let size = file_terms_size(store, &of_below).await?.unwrap_or(0);
                    // Blame holds the versions below a merge all at once.
                    merged += if edges.len() > 1 { size } else { 0 };
                    if size > limits.max_diff_side_bytes || merged > limits.max_merge_path_bytes {
                        return Ok(None);
                    }
                    if of_below == value {
                        continue;
                    }
                    let texts = async {
                        if own.is_none() {
                            let labels = visited.tree().labels().clone();
                            own = Some(diff_content(store, &path, value.clone(), &labels).await?.0);
                        }
                        let labels = below.tree().labels().clone();
                        diff_content(store, &path, of_below, &labels).await
                    };
                    match texts.await {
                        Err(err) if merges::is_too_complex(&err) => return Ok(None),
                        text => {
                            let own = own.as_ref().expect("read above");
                            if lines::Work::default()
                                .compare(&limits, own, &text?.0)
                                .is_err()
                            {
                                return Ok(None);
                            }
                        }
                    }
                }
            }
            drop(graph);

            let mut annotator = FileAnnotator::with_file_content(&commit, &path, text.to_vec());
            annotator
                .compute(repo.as_ref(), &ResolvedRevsetExpression::commits(touched))
                .await?;
            job::check()?;
            let annotation = annotator.to_annotation();
            let (origin, _) = annotation.line_origins().nth(line).ok_or_else(|| {
                ApiError::internal(format!("line {line} is past the end of {path:?}"))
            })?;
            Ok(origin
                .ok()
                .map(|origin| (origin.commit_id.clone(), origin.line_number)))
        })
        .await
    }
}

/// The text of `read`, unless its file terms are over `max_side` bytes together.
async fn read_text(repo: &ReadonlyRepo, read: &TextRead, max_side: u64) -> ApiResult<FileText> {
    let store = repo.store();
    let commit = store
        .get_commit_async(&read.commit)
        .await
        .map_err(backend_err)?;
    let tree = match read.side {
        DiffSide::New => commit.tree(),
        DiffSide::Old => match merges::parent_tree(repo, &commit).await {
            Err(err) if TooComplex::of(&err).is_some() => return Ok(FileText::TooLarge),
            tree => tree.map_err(backend_err)?,
        },
    };
    tree_text(store, &tree, &read.path, max_side).await
}

/// The text of `path` in `tree`, unless its file terms are over `max_side` bytes together.
async fn tree_text(
    store: &Store,
    tree: &MergedTree,
    path: &RepoPath,
    max_side: u64,
) -> ApiResult<FileText> {
    let value = tree.path_value(path).await.map_err(backend_err)?;
    if file_terms_size(store, &value).await?.unwrap_or(0) > max_side {
        return Ok(FileText::TooLarge);
    }
    let (content, _) = match diff_content(store, path, value, tree.labels()).await {
        Err(err) if merges::is_too_complex(&err) => return Ok(FileText::TooLarge),
        content => content?,
    };
    if is_binary(&content) {
        return Ok(FileText::Binary);
    }
    Ok(FileText::Text(content))
}

/// The lines of `text`; a last line without a newline counts.
pub fn line_count(text: &[u8]) -> usize {
    text.split_inclusive(|byte| *byte == b'\n').count()
}

/// Where line `line` of `from` is in `to`, by jj's line diff of the two; `None` when it was
/// changed or removed (or is past the end of `from`).
pub fn map_line(from: &[u8], to: &[u8], line: usize) -> Option<usize> {
    let diff = ContentDiff::by_line([from, to]);
    let (mut from_line, mut to_line) = (0, 0);
    for hunk in diff.hunks() {
        let from_lines = line_count(hunk.contents[0]);
        let to_lines = line_count(hunk.contents[1]);
        if line < from_line + from_lines {
            return match hunk.kind {
                DiffHunkKind::Matching => Some(to_line + (line - from_line)),
                DiffHunkKind::Different => None,
            };
        }
        from_line += from_lines;
        to_line += to_lines;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_map_through_unchanged_regions_only() {
        let from = b"a\nb\nc\nd\n";
        let to = b"x\na\nb\nC\nd";
        assert_eq!(map_line(from, to, 0), Some(1));
        assert_eq!(map_line(from, to, 1), Some(2));
        assert_eq!(map_line(from, to, 2), None);
        assert_eq!(
            map_line(from, to, 3),
            None,
            "a missing final newline changes the line"
        );
        assert_eq!(map_line(from, to, 4), None);
        assert_eq!(map_line(b"a\nb", b"a\nb", 1), Some(1));
        assert_eq!(line_count(b""), 0);
        assert_eq!(line_count(b"a\nb"), 2);
        assert_eq!(line_count(b"a\n"), 1);
    }
}
