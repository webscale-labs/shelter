//! Line origins and line maps of a file, for diff comment threads
//! ([`crate::server::proposals::threads`]).
//!
//! - [`Snapshot::file_texts`]: the text of a path on either side of a commit's diff, as the diff
//!   shows it: the `new` side is the commit's tree, the `old` side the merge of its parents' trees
//!   ([`merge_commit_trees`]). A conflicted side is materialized with jj's diff-style markers, a
//!   symlink is its target, an absent path is empty. A side whose file terms are over
//!   [`Limits::max_diff_side_bytes`](crate::server::project::Limits::max_diff_side_bytes) is not
//!   read ([`FileText::TooLarge`]).
//! - [`Snapshot::line_origin`]: blame (`jj file annotate`, [`FileAnnotator`]) of one line of a
//!   commit within `base..commit`: the commit of that range that last changed the line, and the
//!   line's number there, or `None` when no commit of the range touched it.
//! - [`map_line`]: where a line of one text is in another, by jj's line diff; `None` when the
//!   line was changed or removed.
//!
//! Lines are 0-based here; the API numbers them from 1.

use bytes::Bytes;
use jj_lib::annotate::FileAnnotator;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeValue;
use jj_lib::conflicts::ConflictMarkerStyle;
use jj_lib::conflicts::ConflictMaterializeOptions;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_merge_result_to_bytes;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::diff::ContentDiff;
use jj_lib::diff::DiffHunkKind;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::rewrite::merge_commit_trees;
use jj_lib::store::Store;

use crate::server::enums::DiffSide;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files::file_terms_size;
use crate::server::repo::files::is_binary;
use crate::server::repo::files::stop_if_cancelled;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::ResolveError;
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
    /// so it was not read.
    TooLarge,
}

impl Snapshot {
    /// The texts of `reads`, in order, read in one job under
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn file_texts(&self, reads: Vec<TextRead>) -> ApiResult<Vec<FileText>> {
        let repo = self.repo.repo.clone();
        let limits = self.project.limits().clone();
        job::run(&self.project, Some(limits.revset_timeout), move || {
            futures::executor::block_on(async {
                let store = repo.store();
                let mut texts = Vec::with_capacity(reads.len());
                for read in reads {
                    stop_if_cancelled()?;
                    let commit = store
                        .get_commit_async(&read.commit)
                        .await
                        .map_err(backend_err)?;
                    let tree = match read.side {
                        DiffSide::New => commit.tree(),
                        DiffSide::Old => {
                            let parents = commit.parents().await.map_err(backend_err)?;
                            merge_commit_trees(repo.as_ref(), &parents)
                                .await
                                .map_err(backend_err)?
                        }
                    };
                    texts.push(
                        tree_text(store, &tree, &read.path, limits.max_diff_side_bytes).await?,
                    );
                }
                Ok(texts)
            })
        })
        .await
    }

    /// The commit of `base..commit` that last changed line `line` of `text`, the content of
    /// `path` in `commit`, and the line's number in that commit; `None` when no commit of the
    /// range changed it (it comes from `base` or another ancestor outside the range). Runs as a
    /// job under [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn line_origin(
        &self,
        base: &CommitId,
        commit: &CommitId,
        path: &RepoPath,
        text: Bytes,
        line: usize,
    ) -> ApiResult<Option<(CommitId, usize)>> {
        let repo = self.repo.repo.clone();
        let (base, commit, path) = (base.clone(), commit.clone(), path.to_owned());
        let timeout = self.project.limits().revset_timeout;
        job::run(&self.project, Some(timeout), move || {
            futures::executor::block_on(async {
                let mut annotator = FileAnnotator::with_file_content(&commit, &path, text.to_vec());
                let domain = ResolvedRevsetExpression::commits(vec![base])
                    .range(&ResolvedRevsetExpression::commits(vec![commit]));
                annotator
                    .compute(repo.as_ref(), &domain)
                    .await
                    .map_err(|err| ApiError::from(ResolveError::from(err)))?;
                stop_if_cancelled()?;
                let annotation = annotator.to_annotation();
                let (origin, _) = annotation.line_origins().nth(line).ok_or_else(|| {
                    ApiError::internal(format!("line {line} is past the end of {path:?}"))
                })?;
                Ok(origin
                    .ok()
                    .map(|origin| (origin.commit_id.clone(), origin.line_number)))
            })
        })
        .await
    }
}

/// The text of `path` in `tree`, unless its file terms are over `max_side` bytes together.
async fn tree_text(
    store: &std::sync::Arc<Store>,
    tree: &MergedTree,
    path: &RepoPath,
    max_side: u64,
) -> ApiResult<FileText> {
    let value = tree.path_value(path).await.map_err(backend_err)?;
    if file_terms_size(store, &value).await?.unwrap_or(0) > max_side {
        return Ok(FileText::TooLarge);
    }
    let content: Bytes = match value.as_resolved() {
        Some(None | Some(TreeValue::Tree(_))) => Bytes::new(),
        Some(Some(TreeValue::File { id, .. })) => ShelterBackend::of(store)
            .read_file_bytes(id)
            .await
            .map_err(backend_err)?,
        _ => match materialize_tree_value(store, path, value, tree.labels())
            .await
            .map_err(backend_err)?
        {
            MaterializedTreeValue::Absent | MaterializedTreeValue::Tree(_) => Bytes::new(),
            MaterializedTreeValue::AccessDenied(err) => {
                return Err(ApiError::internal(format!("reading {path:?}: {err}")));
            }
            MaterializedTreeValue::Symlink { target, .. } => Bytes::from(target),
            MaterializedTreeValue::GitSubmodule(id) => {
                Bytes::from(format!("Subproject commit {id}\n"))
            }
            MaterializedTreeValue::FileConflict(file) => {
                let options = ConflictMaterializeOptions {
                    marker_style: ConflictMarkerStyle::Diff,
                    marker_len: None,
                    merge: store.merge_options().clone(),
                };
                let content =
                    materialize_merge_result_to_bytes(&file.contents, &file.labels, &options);
                Bytes::from(Vec::from(content))
            }
            MaterializedTreeValue::OtherConflict { id, labels } => {
                Bytes::from(id.describe(&labels))
            }
            MaterializedTreeValue::File(mut file) => {
                Bytes::from(file.read_all(path).await.map_err(backend_err)?)
            }
        },
    };
    if is_binary(&content, false) {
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
