//! Conflicts of a commit's tree: which paths are unresolved, what kind of conflict each is, and
//! a conflicted file's content as regions, with jj's merge semantics.
//!
//! A path is conflicted when its merged value has more than one term after jj's trivial
//! resolution ([`MergedTree::conflicts`]). It is classified on its simplified terms (pairs of
//! equal removed and added terms dropped, as `jj resolve --list` does), by the first rule that
//! holds:
//!
//! 1. `type`: the present terms are of different kinds (file, symlink, directory, submodule).
//! 2. `modify-delete`: a side (added term) is absent, so one side deletes what another keeps.
//! 3. `type`: every present term is a symlink or every one a submodule, with different targets.
//!    jj has no content merge for them (`MaterializedTreeValue::OtherConflict`).
//! 4. `executable`: the terms are files whose contents resolve trivially to one file (jj's
//!    `resolve_trivial` with the store's `same-change` option), so only the executable bits
//!    disagree.
//! 5. `binary`: a present file is binary by the rule files and diffs share
//!    ([`is_binary_head`]), judged on its first [`BINARY_SNIFF_BYTES`] bytes.
//! 6. `add-add`: no base (removed term) is present: every side added the file.
//! 7. `content`: files whose contents differ; an absent base reads as empty, as in jj.
//!
//! The content of a `content` or `add-add` conflict comes from [`merge_hunks`] over the file
//! terms simplified by file ID ([`try_materialize_file_conflict_value`]), exactly what jj writes
//! conflict markers for: each resolved hunk is a resolved region, each conflicted hunk a conflict
//! region of its sides (added terms) and bases (removed terms). The other kinds have one conflict
//! region whose terms each hold one line describing the entry (none for an absent term of a
//! `modify-delete` conflict). Term labels are jj's: the simplified `ConflictLabels`, or `side #n`
//! and `base`/`base #n` without them, with ` (no terminating newline)` for a content term that
//! does not end with a newline, as in jj's markers.
//!
//! The regions are bounded: a conflict whose file terms together are over
//! [`Limits::max_diff_side_bytes`] is not read, and the regions stop before they pass
//! [`Limits::max_conflict_lines`] lines; either way the conflict is `truncated`. A listing of
//! conflicted paths stops after [`Limits::max_conflicted_paths`].
//!
//! [`Limits::max_diff_side_bytes`]: crate::server::project::Limits::max_diff_side_bytes
//! [`Limits::max_conflict_lines`]: crate::server::project::Limits::max_conflict_lines
//! [`Limits::max_conflicted_paths`]: crate::server::project::Limits::max_conflicted_paths

use std::sync::Arc;

use bstr::BString;
use futures::StreamExt as _;
use jj_lib::backend::CommitId;
use jj_lib::backend::FileId;
use jj_lib::backend::TreeValue;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::try_materialize_file_conflict_value;
use jj_lib::files::MergeResult;
use jj_lib::files::merge_hunks;
use jj_lib::merge::Merge;
use jj_lib::merge::MergedTreeValue;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::store::Store;
use jj_lib::tree_merge::MergeOptions;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files::BINARY_SNIFF_BYTES;
use crate::server::repo::files::file_terms_size;
use crate::server::repo::files::is_binary_head;
use crate::server::repo::files::shown_target;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::lines;
use crate::server::repo::merges;
use crate::server::repo::snapshot;
use crate::server::repo::snapshot::ResolveError;
use crate::server::repo::snapshot::Snapshot;

/// Bytes of a label that count as one line ([`ConflictRegion::line_count`]).
const LABEL_LINE_BYTES: usize = 256;

/// jj's note on a conflict term without a final newline.
const NO_ENDING_EOL_COMMENT: &str = "(no terminating newline)";

/// What a conflicted path disagrees about, as `ConflictView` names it; see the
/// [module documentation](self) for the rules.
#[treat::schema(module = "reads", rename_all = "kebab-case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictKind {
    /// Files whose contents differ.
    Content,
    /// A side deletes what another side keeps.
    ModifyDelete,
    /// Every side added the file; there is no base.
    AddAdd,
    /// A file is binary.
    Binary,
    /// Only the executable bits differ.
    Executable,
    /// Different kinds of entries (file, symlink, directory, submodule), or symlinks or
    /// submodules with different targets.
    Type,
}

/// One conflicted path of a commit.
#[treat::schema(module = "reads", rename = "ConflictedPath")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictSummary {
    pub path: String,
    pub kind: ConflictKind,
}

/// One term of a conflict: a side or a base. `label` is jj's label of the term; when it names
/// a commit (`qpvuntsm 90bbf324 "Fix the parser" (rebase destination)`), its change ID, commit ID
/// (as short as jj wrote them) and description are read out of it. `lines` have no terminators:
/// no trailing `""` for a final newline, none for an empty term; a carriage return stays. A
/// content term without a final newline has ` (no terminating newline)` at the end of its label,
/// as in jj's markers. A term of a file-level conflict holds one line describing the entry.
#[treat::schema(module = "reads")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictTerm {
    pub label: String,
    pub change_id: Option<String>,
    pub commit_id: Option<String>,
    pub description: Option<String>,
    pub lines: Vec<String>,
}

/// Whether a conflict region is text every side agrees on or a conflict.
#[treat::schema(module = "reads", rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionKind {
    Resolved,
    Conflict,
}

/// A stretch of a conflicted file: `resolved` has the `lines` every side agrees on, `conflict`
/// has jj's n + 1 `sides` and n `bases`.
#[treat::schema(module = "reads")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRegion {
    pub kind: RegionKind,
    pub lines: Vec<String>,
    pub sides: Vec<ConflictTerm>,
    pub bases: Vec<ConflictTerm>,
}

/// A conflicted file. A `content` or `add-add` conflict has its content as regions; the other
/// kinds have one conflict region whose terms describe their entries.
#[treat::schema(module = "reads", rename = "ConflictFileView")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictFileData {
    pub path: String,
    pub kind: ConflictKind,
    pub regions: Vec<ConflictRegion>,
    /// `regions` is not the whole conflict: its files together are larger than
    /// [`Limits::max_diff_side_bytes`] (no regions), or it has more than
    /// [`Limits::max_conflict_lines`] lines (the regions up to there).
    ///
    /// [`Limits::max_diff_side_bytes`]: crate::server::project::Limits::max_diff_side_bytes
    /// [`Limits::max_conflict_lines`]: crate::server::project::Limits::max_conflict_lines
    pub truncated: bool,
}

impl ConflictFileData {
    /// The bytes of the regions.
    pub fn bytes(&self) -> usize {
        let of = |lines: &[String]| lines.iter().map(|line| line.len() + 24).sum::<usize>();
        (self.regions.iter())
            .map(|region| {
                let terms = region.sides.iter().chain(&region.bases);
                let terms = terms.map(|term| of(&term.lines) + 2 * term.label.len());
                of(&region.lines) + terms.sum::<usize>()
            })
            .sum()
    }

    /// The lines of the regions, each of every term, counting a term or region without lines as one.
    pub fn line_count(&self) -> usize {
        self.regions.iter().map(ConflictRegion::line_count).sum()
    }
}

impl ConflictRegion {
    pub fn resolved(lines: Vec<String>) -> Self {
        Self {
            kind: RegionKind::Resolved,
            lines,
            sides: Vec::new(),
            bases: Vec::new(),
        }
    }

    pub fn conflict(sides: Vec<ConflictTerm>, bases: Vec<ConflictTerm>) -> Self {
        Self {
            kind: RegionKind::Conflict,
            lines: Vec::new(),
            sides,
            bases,
        }
    }

    fn line_count(&self) -> usize {
        // A long label, which each region repeats, counts like the lines it takes the room of.
        let terms = (self.sides.iter().chain(&self.bases))
            .map(|term| term.lines.len().max(1) + term.label.len() / LABEL_LINE_BYTES);
        (self.lines.len() + terms.sum::<usize>()).max(1)
    }
}

/// The conflicted paths of a commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictedPaths {
    /// In path order, at most
    /// [`Limits::max_conflicted_paths`](crate::server::project::Limits::max_conflicted_paths).
    pub paths: Vec<ConflictSummary>,
    /// The commit has more conflicted paths.
    pub truncated: bool,
}

impl Snapshot {
    /// The unresolved paths of the tree of `commit`, in path order, with their kinds.
    pub async fn conflicted_paths(&self, commit: &CommitId) -> ApiResult<ConflictedPaths> {
        let commit = commit.clone();
        let limits = self.project.limits();
        let max_paths = limits.max_conflicted_paths;
        self.job(limits.revset_timeout, move |repo| async move {
            let store = repo.store();
            let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
            job::count_reads(job::Reads::Diff);
            merges::check_width(&commit.tree())
                .await
                .map_err(backend_err)?;
            let mut paths = Vec::new();
            for (path, value) in commit.tree().conflicts() {
                job::check()?;
                if paths.len() == max_paths {
                    return Ok(ConflictedPaths {
                        paths,
                        truncated: true,
                    });
                }
                let value = value.map_err(backend_err)?.simplify();
                paths.push(ConflictSummary {
                    kind: classify(store, &value).await?,
                    path: path.as_internal_file_string().to_owned(),
                });
            }
            Ok(ConflictedPaths {
                paths,
                truncated: false,
            })
        })
        .await
    }

    /// The conflict at `path` in the tree of `commit`; `None` when the path is absent, resolved,
    /// or a directory.
    pub async fn conflict_file(
        &self,
        commit: &CommitId,
        path: &RepoPath,
    ) -> ApiResult<Option<ConflictFileData>> {
        let commit = commit.clone();
        let path = path.to_owned();
        let limits = self.project.limits();
        let (max_lines, max_side) = (limits.max_conflict_lines, limits.max_diff_side_bytes);
        self.job(limits.revset_timeout, move |repo| async move {
            let store = repo.store();
            let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
            job::count_reads(job::Reads::Diff);
            let tree = commit.tree();
            let value = tree.path_value(&path).await.map_err(backend_err)?;
            if value.is_resolved() || value.is_tree() {
                return Ok(None);
            }
            conflict_data(store, &path, value, tree.labels(), max_lines, max_side)
                .await
                .map(Some)
        })
        .await
    }

    /// At most `limit` commits of `revset` whose trees are conflicted, in jj's order: jj's
    /// `(revset) & conflicts()`. Stops after
    /// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout).
    pub async fn conflicted_commits(
        &self,
        revset: &str,
        limit: usize,
    ) -> Result<Vec<CommitId>, ResolveError> {
        let repo = self.repo.clone();
        let revset = revset.to_owned();
        job::run(&self.project, Some(self.timeout()), move || {
            let expression = snapshot::parse(&repo, &revset)?.intersection(
                &ResolvedRevsetExpression::filter(RevsetFilterPredicate::HasConflict),
            );
            let evaluated = expression.evaluate(repo.repo.as_ref())?;
            futures::executor::block_on(async {
                let mut stream = evaluated.stream();
                let mut ids = Vec::new();
                while ids.len() < limit {
                    let Some(id) = stream.next().await else {
                        break;
                    };
                    job::check()?;
                    ids.push(id?);
                }
                Ok(ids)
            })
        })
        .await
    }
}

/// The conflict of the unresolved `value` at `path`, whose terms `labels` names: its regions up
/// to `max_lines` lines, if its file terms together have at most `max_side` bytes.
pub(super) async fn conflict_data(
    store: &Arc<Store>,
    path: &RepoPath,
    value: MergedTreeValue,
    labels: &ConflictLabels,
    max_lines: usize,
    max_side: u64,
) -> ApiResult<ConflictFileData> {
    let (simple_labels, simple) = labels.simplify_with(&value);
    let kind = classify(store, &simple).await?;
    let (regions, truncated) = match kind {
        ConflictKind::Content | ConflictKind::AddAdd => {
            if file_terms_size(store, &value).await?.unwrap_or(0) > max_side {
                (Vec::new(), true)
            } else {
                let file = try_materialize_file_conflict_value(store, path, &value, labels)
                    .await
                    .map_err(backend_err)?
                    .ok_or_else(|| {
                        ApiError::internal(format!("{path:?} is not a conflict of files"))
                    })?;
                let project = ShelterBackend::of(store).project().map_err(backend_err)?;
                match lines::Work::default().merge(project.limits(), &file.contents) {
                    Ok(()) => content_regions(
                        &file.contents,
                        &file.labels,
                        store.merge_options(),
                        max_lines,
                    )?,
                    Err(_) => (Vec::new(), true),
                }
            }
        }
        ConflictKind::ModifyDelete
        | ConflictKind::Binary
        | ConflictKind::Executable
        | ConflictKind::Type => {
            let mut described = Vec::with_capacity(simple.as_slice().len());
            for term in simple.iter() {
                described.push((describe(store, path, term.as_ref(), kind).await?, false));
            }
            let region = conflict_region(Merge::from_vec(described), &simple_labels);
            if region.line_count() > max_lines {
                (Vec::new(), true)
            } else {
                (vec![region], false)
            }
        }
    };
    Ok(ConflictFileData {
        path: path.as_internal_file_string().to_owned(),
        kind,
        regions,
        truncated,
    })
}

/// The kind of the simplified conflict `value`.
async fn classify(store: &Store, value: &MergedTreeValue) -> ApiResult<ConflictKind> {
    let mut kinds = value.iter().flatten().map(std::mem::discriminant);
    let first = kinds.next();
    if kinds.any(|kind| Some(kind) != first) {
        return Ok(ConflictKind::Type);
    }
    if value.adds().any(Option::is_none) {
        return Ok(ConflictKind::ModifyDelete);
    }
    let Some(ids) = value.to_file_merge() else {
        return Ok(ConflictKind::Type);
    };
    if ids
        .resolve_trivial(store.merge_options().same_change)
        .is_some()
    {
        return Ok(ConflictKind::Executable);
    }
    for id in ids.iter().flatten() {
        job::check()?;
        if file_is_binary(store, id).await? {
            return Ok(ConflictKind::Binary);
        }
    }
    if value.removes().all(Option::is_none) {
        return Ok(ConflictKind::AddAdd);
    }
    Ok(ConflictKind::Content)
}

/// Whether the file `id` is binary ([`is_binary_head`]), judged on its first
/// [`BINARY_SNIFF_BYTES`] bytes, which are all that is decoded.
async fn file_is_binary(store: &Store, id: &FileId) -> ApiResult<bool> {
    let (head, size) = ShelterBackend::of(store)
        .read_file_head(id, BINARY_SNIFF_BYTES)
        .await
        .map_err(backend_err)?;
    Ok(is_binary_head(&head, size))
}

/// One line describing the entry `term` of a conflict of `kind`.
async fn describe(
    store: &Store,
    path: &RepoPath,
    term: Option<&TreeValue>,
    kind: ConflictKind,
) -> ApiResult<Vec<String>> {
    let line = match term {
        // An absent side of a modify/delete conflict has no lines: it deletes the file.
        None if kind == ConflictKind::ModifyDelete => return Ok(Vec::new()),
        None => "Absent.".to_owned(),
        Some(TreeValue::File {
            executable: false, ..
        }) => "Regular file.".to_owned(),
        Some(TreeValue::File {
            executable: true, ..
        }) => "Executable file.".to_owned(),
        Some(TreeValue::Symlink(id)) => {
            let target = store.read_symlink(path, id).await.map_err(backend_err)?;
            format!("Symbolic link to {}.", shown_target(&target))
        }
        Some(TreeValue::Tree(_)) => "Directory.".to_owned(),
        Some(TreeValue::GitSubmodule(id)) => format!("Git submodule at commit {}.", id.hex()),
    };
    Ok(vec![line])
}

/// The regions of the file contents `contents`, merged hunk by hunk as jj merges them, up to
/// `max_lines` lines ([`ConflictFileData::line_count`]); whether they stopped there.
fn content_regions(
    contents: &Merge<BString>,
    labels: &ConflictLabels,
    options: &MergeOptions,
    max_lines: usize,
) -> ApiResult<(Vec<ConflictRegion>, bool)> {
    let hunks = match merge_hunks(contents, options) {
        MergeResult::Resolved(content) => vec![Merge::resolved(content)],
        MergeResult::Conflict(hunks) => hunks,
    };
    let mut regions: Vec<ConflictRegion> = Vec::new();
    let mut left = max_lines;
    for hunk in hunks {
        job::check()?;
        if let Some(content) = hunk.as_resolved() {
            let mut new = lines(content);
            if new.is_empty() {
                continue;
            }
            let cut = new.len() > left;
            new.truncate(left);
            left -= new.len();
            // Neighbouring resolved hunks share one region.
            let last = regions.last_mut();
            if let Some(last) = last.filter(|last| last.kind == RegionKind::Resolved) {
                last.lines.extend(new);
            } else if !new.is_empty() {
                regions.push(ConflictRegion::resolved(new));
            }
            if cut {
                return Ok((regions, true));
            }
            continue;
        }
        if hunk.as_slice().len() > left {
            return Ok((regions, true));
        }
        let ends_open = |content: &BString| content.last().is_some_and(|last| *last != b'\n');
        let region = conflict_region(
            hunk.map(|content| (lines(content), ends_open(content))),
            labels,
        );
        let Some(rest) = left.checked_sub(region.line_count()) else {
            return Ok((regions, true));
        };
        left = rest;
        regions.push(region);
    }
    Ok((regions, false))
}

/// The region of a conflicted hunk, labelled as jj labels it (`build_hunk_sides` in jj's
/// `conflicts.rs`): the lines of its terms, and whether each lacks a final newline.
fn conflict_region(hunk: Merge<(Vec<String>, bool)>, labels: &ConflictLabels) -> ConflictRegion {
    let (bases, sides) = hunk.into_removes_adds();
    let num_bases = bases.len();
    let bases = bases.enumerate().map(|(index, (lines, no_eol))| {
        let label = match labels.get_remove(index) {
            Some(label) => label.to_owned(),
            None if num_bases == 1 => "base".to_owned(),
            None => format!("base #{}", index + 1),
        };
        term(label, no_eol, lines)
    });
    let sides = sides.enumerate().map(|(index, (lines, no_eol))| {
        let label = labels.get_add(index);
        let label = label.map_or_else(|| format!("side #{}", index + 1), str::to_owned);
        term(label, no_eol, lines)
    });
    ConflictRegion::conflict(sides.collect(), bases.collect())
}

fn term(mut label: String, no_eol: bool, lines: Vec<String>) -> ConflictTerm {
    if no_eol {
        label.push(' ');
        label.push_str(NO_ENDING_EOL_COMMENT);
    }
    let (change_id, commit_id, description) = match parse_commit_label(&label) {
        Some((change, commit, description)) => (
            Some(change.to_owned()),
            Some(commit.to_owned()),
            description.map(str::to_owned),
        ),
        None => (None, None, None),
    };
    ConflictTerm {
        label,
        change_id,
        commit_id,
        description,
        lines,
    }
}

/// The lines of `content` without terminators: no trailing `""` for a final newline, none for
/// empty content. A carriage return before a newline stays. Invalid UTF-8 is replaced.
fn lines(content: &[u8]) -> Vec<String> {
    let mut lines: Vec<String> = content
        .split(|byte| *byte == b'\n')
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect();
    if content.is_empty() || content.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

/// The change ID, commit ID and description that jj's label of a commit names, like
/// `qpvuntsm 90bbf324 "Fix the parser" (rebase destination)`: a reverse-hex change ID (with an
/// optional `/n` divergence offset), a hex commit ID, then an optional quoted description and
/// an optional parenthesized note. A trailing ` (no terminating newline)` is ignored. This is
/// the UI's `COMMIT_LABEL` (`conflict-view.tsx`); an empty description counts as none.
fn parse_commit_label(label: &str) -> Option<(&str, &str, Option<&str>)> {
    let label = label
        .strip_suffix(NO_ENDING_EOL_COMMENT)
        .map_or(label, |rest| rest.strip_suffix(' ').unwrap_or(rest));
    let (head, rest) = label.split_once(' ')?;
    let change = head
        .split_once('/')
        .map_or(Some(head), |(change, offset)| {
            (!offset.is_empty() && offset.bytes().all(|byte| byte.is_ascii_digit()))
                .then_some(change)
        })?;
    if change.is_empty() || !change.bytes().all(|byte| (b'k'..=b'z').contains(&byte)) {
        return None;
    }
    let commit_len = rest
        .bytes()
        .take_while(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        .count();
    if commit_len == 0 {
        return None;
    }
    let (commit, rest) = rest.split_at(commit_len);
    if rest.contains('\n') {
        return None;
    }
    let is_note = |text: &str| {
        text.strip_prefix(" (")
            .and_then(|text| text.strip_suffix(')'))
            .is_some_and(|inner| !inner.contains(['(', ')']))
    };
    if rest.is_empty() || is_note(rest) {
        return Some((change, commit, None));
    }
    let quoted = rest.strip_prefix(" \"")?;
    // The description is greedy: the longest one that leaves a quote and an optional note.
    let description = if let Some(description) = quoted.strip_suffix('"') {
        description
    } else {
        let open = quoted.rfind('(')?;
        let (before, note) = quoted.split_at(open);
        let description = before.strip_suffix("\" ")?;
        if !is_note(&format!(" {note}")) {
            return None;
        }
        description
    };
    Some((
        change,
        commit,
        (!description.is_empty()).then_some(description),
    ))
}

#[cfg(test)]
mod tests {
    use super::lines;
    use super::parse_commit_label;

    #[test]
    fn lines_drop_terminators_but_keep_carriage_returns() {
        assert_eq!(lines(b""), Vec::<String>::new());
        assert_eq!(lines(b"\n"), [""]);
        assert_eq!(lines(b"a\nb"), ["a", "b"]);
        assert_eq!(lines(b"a\r\nb\n"), ["a\r", "b"]);
    }

    #[test]
    fn commit_labels_parse_like_the_ui() {
        assert_eq!(
            parse_commit_label("qpvuntsm 90bbf324 \"Fix the parser\" (rebase destination)"),
            Some(("qpvuntsm", "90bbf324", Some("Fix the parser")))
        );
        assert_eq!(
            parse_commit_label("qpvuntsm/1 90bbf324 \"say \"hi\"\" (no terminating newline)"),
            Some(("qpvuntsm", "90bbf324", Some("say \"hi\"")))
        );
        assert_eq!(
            parse_commit_label("zsuskuln 3fcbaef9 (parents of rebased revision)"),
            Some(("zsuskuln", "3fcbaef9", None))
        );
        assert_eq!(
            parse_commit_label("zsuskuln 3fcbaef9"),
            Some(("zsuskuln", "3fcbaef9", None))
        );
        assert_eq!(parse_commit_label("side #1"), None);
        assert_eq!(parse_commit_label("left"), None);
        assert_eq!(parse_commit_label("abc 3fcbaef9"), None);
    }
}
