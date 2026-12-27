//! Merges of commits' trees with bounded work.
//!
//! jj merges the parents of a merge commit to compare it with them, to rebase it, and to find the
//! commits that change a path. A pushed history decides what that costs, and nothing interrupts
//! jj while it works on it:
//!
//! * jj looks for the common ancestors of the parents, one parent after another, and merges those
//!   the same way when there are several. Histories that cross make that grow with every level.
//! * Every term of the merge is then compared with the others. A parent that is a conflict brings
//!   all of its terms.
//! * The versions of a file on all sides are read and merged in memory, line by line.
//!
//! So everything in the server that merges trees goes through this module, which does the first
//! step itself and counts: the history it walks ([`Limits::max_merge_steps`]) and the terms
//! ([`Limits::max_merge_terms`]). The third step is counted by the backend as jj reads
//! ([`job::Reads`], [`lines`]). Past a limit the work ends with [`TooComplex`], which callers answer as
//! `too_complex`. Within the limits the results are exactly jj's.
//!
//! jj also merges on its own, where no other code can step in: to evaluate `empty()`,
//! `diff_lines()` and the filter on a path in a revset. [`guard`] replaces those filters.
//!
//! A tree that is a conflict of many sides costs that many times as much to list, to compare, and
//! to merge as another, in memory too. [`check_width`] counts that before.
//!
//! [`Limits::max_merge_steps`]: crate::server::project::Limits::max_merge_steps
//! [`Limits::max_merge_terms`]: crate::server::project::Limits::max_merge_terms

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use bstr::BString;
use futures::FutureExt as _;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::CommitId;
use jj_lib::backend::TreeId;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::commit::conflict_label_for_commits;
use jj_lib::commit_builder::CommitBuilder;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::conflicts::MaterializedTreeValue;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::diff::ContentDiff;
use jj_lib::diff::DiffHunkKind;
use jj_lib::files;
use jj_lib::fileset::FilesetExpression;
use jj_lib::index::IndexError;
use jj_lib::index::ResolvedChangeTargets;
use jj_lib::matchers::Matcher;
use jj_lib::matchers::Visit;
use jj_lib::merge::Merge;
use jj_lib::merge::MergedTreeValue;
use jj_lib::merge::SameChange;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::MutableRepo;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::repo_path::RepoPathComponent;
use jj_lib::revset::DiffMatchSide;
use jj_lib::revset::ResolvedRevsetExpression;
use jj_lib::revset::RevsetExpression;
use jj_lib::revset::RevsetFilterExtension;
use jj_lib::revset::RevsetFilterPredicate;
use jj_lib::store::Store;
use jj_lib::str_util::StringExpression;
use jj_lib::str_util::StringMatcher;
use jj_lib::tree_merge::merge_trees;
use jj_lib::tree_merge::resolve_file_values;
use treat::axum::http::StatusCode;

use crate::server::error::ApiError;
use crate::server::graph::CommitGraph;
use crate::server::graph::NodeIndex;
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::lines;

/// Why the server does not merge some trees: what a limit of [`Limits`] stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TooComplex {
    #[error("too complex to compare here: the history has too many ways between the parents")]
    History,
    #[error("too complex to compare here: too many versions have to be merged")]
    Terms,
    #[error("too complex to compare here: the versions to merge are too large together")]
    Bytes,
    #[error(
        "too complex to compare here: the lines of the versions differ too much in their order"
    )]
    Lines,
}

impl From<TooComplex> for BackendError {
    fn from(err: TooComplex) -> Self {
        Self::Other(err.into())
    }
}

impl TooComplex {
    /// The limit that `err` reports, if it is one.
    pub fn of(err: &BackendError) -> Option<Self> {
        match err {
            BackendError::Other(err) => err.downcast_ref().copied(),
            _ => None,
        }
    }

    /// The limit that `err`, made from one, reports.
    pub fn of_api(err: &ApiError) -> Option<Self> {
        let all = [Self::History, Self::Terms, Self::Bytes, Self::Lines];
        let mut same = all.into_iter().filter(|_| is_too_complex(err));
        same.find(|kind| kind.to_string() == err.message)
    }
}

/// Commits that `fork_point()` and `merge_point()` take.
const MAX_POINTS: usize = 100;

/// The code of a refusal by a limit of merges.
pub const TOO_COMPLEX: &str = "too_complex";

impl From<TooComplex> for ApiError {
    fn from(err: TooComplex) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            TOO_COMPLEX,
            err.to_string(),
        )
    }
}

/// Whether `err` is such a refusal.
pub fn is_too_complex(err: &ApiError) -> bool {
    err.code == TOO_COMPLEX
}

fn project_of(repo: &dyn Repo) -> BackendResult<Arc<Project>> {
    ShelterBackend::of(repo.store()).project()
}

/// jj's `merge_commit_trees`: the merge of the trees of `commits`, with the conflicts resolved
/// that jj can resolve.
pub async fn merge_commit_trees(repo: &dyn Repo, commits: &[Commit]) -> BackendResult<MergedTree> {
    if let [commit] = commits {
        return Ok(commit.tree());
    }
    job::count_reads(job::Reads::Merge);
    resolve(merge_unresolved(repo, commits).await?).await
}

/// jj's `MergedTree::resolve`, which in a debug build merges everything twice.
async fn resolve(tree: MergedTree) -> BackendResult<MergedTree> {
    let store = tree.store().clone();
    width(&tree, true).await?;
    let (ids, labels) = tree.into_tree_ids_and_labels();
    let merged = merge_trees(&store, ids).await?;
    let (labels, merged) = match merged.is_resolved() {
        true => (ConflictLabels::unlabeled(), merged),
        false => labels.simplify_with(&merged),
    };
    Ok(MergedTree::new(store, merged, labels))
}

/// Trees of more terms than this are counted before jj lists, compares, or merges them.
const FEW_TERMS: usize = 8;

/// Memory that jj takes for each term of an entry.
const ENTRY_BYTES: u64 = 128;

/// Steps ([`Limits::max_line_steps`]) of looking at one term of an entry, whether they differ or not.
const ENTRY_STEPS: u64 = 100;

/// Steps of comparing two terms of an entry.
const TERM_STEPS: u64 = 8;

/// Fails with [`TooComplex`] if `tree` has too many conflicts of too many sides to list it or to
/// compare it with another.
pub async fn check_width(tree: &MergedTree) -> BackendResult<()> {
    width(tree, false).await
}

/// Counts the conflicts of `tree`. jj keeps every term of each one. To merge them (`merging`), it
/// also compares the terms with each other, and writes each folder that has one once per term.
async fn width(tree: &MergedTree, merging: bool) -> BackendResult<()> {
    let ids = tree.tree_ids();
    let terms = ids.as_slice().len() as u64;
    if ids.as_slice().len() <= FEW_TERMS {
        return Ok(());
    }
    let store = tree.store();
    let project = ShelterBackend::of(store).project()?;
    let limits = project.limits();
    let same_change = store.merge_options().same_change == SameChange::Accept;
    let (mut bytes, mut steps) = (0, 0);
    // How often each tree is added more than removed, as `trivial_merge` counts them.
    let mut root: HashMap<TreeId, i64> = HashMap::new();
    for (at, id) in ids.iter().enumerate() {
        *root.entry(id.clone()).or_default() += if at % 2 == 0 { 1 } else { -1 };
    }
    let mut folders = vec![(RepoPathBuf::root(), root)];
    while let Some((path, trees)) = folders.pop() {
        let mut read = Vec::with_capacity(trees.len());
        for (id, count) in trees.into_iter().filter(|(_, count)| *count != 0) {
            job::check().map_err(|err| BackendError::Other(err.into()))?;
            read.push((store.get_tree(path.clone(), &id).await?, count));
        }
        let mut entries: HashMap<&RepoPathComponent, HashMap<Option<&TreeValue>, i64>> =
            HashMap::new();
        for (tree, count) in &read {
            for entry in tree.entries_non_recursive() {
                let values = entries.entry(entry.name()).or_default();
                *values.entry(Some(entry.value())).or_default() += count;
            }
        }
        let all = entries.len() as u64;
        steps += terms * all * ENTRY_STEPS;
        let mut conflicts = 0;
        for (name, mut values) in entries {
            // The terms add up to one, also with those that lack the entry.
            values.insert(None, 1 - values.values().sum::<i64>());
            values.retain(|_, count| *count != 0);
            if values.len() == 1 || values.len() == 2 && same_change {
                continue;
            }
            conflicts += 1;
            let folder: Option<HashMap<TreeId, i64>> = (values.iter())
                .filter_map(|(value, count)| Some(((*value)?, *count)))
                .map(|(value, count)| match value {
                    TreeValue::Tree(id) => Some((id.clone(), count)),
                    _ => None,
                })
                .collect();
            match folder {
                Some(trees) => folders.push((path.join(name), trees)),
                None if merging => steps += terms * terms / 4 * TERM_STEPS,
                None => {}
            }
        }
        if conflicts > 0 {
            bytes += terms * ENTRY_BYTES * if merging { all } else { conflicts };
        }
        if bytes > limits.max_merge_bytes {
            return Err(TooComplex::Bytes.into());
        }
        if steps > limits.max_line_steps {
            return Err(TooComplex::Terms.into());
        }
    }
    Ok(())
}

/// The merge of the parents of `commit`, which its own changes start from.
pub async fn parent_tree(repo: &dyn Repo, commit: &Commit) -> BackendResult<MergedTree> {
    merge_commit_trees(repo, &commit.parents().await?).await
}

/// jj's `merge_commit_trees_no_resolve`.
async fn merge_unresolved(repo: &dyn Repo, commits: &[Commit]) -> BackendResult<MergedTree> {
    Ok(MergedTree::merge_no_resolve(terms(repo, commits).await?))
}

/// The trees that the merge of `commits` consists of, each with its label.
async fn terms(repo: &dyn Repo, commits: &[Commit]) -> BackendResult<Merge<(MergedTree, String)>> {
    let project = project_of(repo)?;
    let ids: Vec<CommitId> = commits.iter().map(|commit| commit.id().clone()).collect();
    let ids = plan(repo, &project, &ids).await?;
    let mut count = Terms::new(project.limits());
    let mut terms = Vec::with_capacity(ids.len());
    for id in &ids {
        let commit = repo.store().get_commit_async(id).await?;
        let term = (commit.tree(), commit.conflict_label());
        count.add(&term)?;
        terms.push(term);
    }
    Ok(Merge::from_vec(terms))
}

/// Counts what jj flattens into one merge.
struct Terms<'a> {
    limits: &'a Limits,
    trees: usize,
    label_bytes: u64,
}

impl<'a> Terms<'a> {
    fn new(limits: &'a Limits) -> Self {
        Self {
            limits,
            trees: 0,
            label_bytes: 0,
        }
    }

    fn add(&mut self, (tree, label): &(MergedTree, String)) -> Result<(), TooComplex> {
        self.trees += tree.tree_ids().as_slice().len();
        if self.trees > self.limits.max_merge_terms {
            return Err(TooComplex::Terms);
        }
        // jj copies the label of a commit, or those of its terms, for each term.
        let labels = tree.labels().as_slice();
        let bytes: usize = labels.iter().map(String::len).sum();
        self.label_bytes += (label.len() + bytes) as u64;
        if self.label_bytes > self.limits.max_merge_path_bytes {
            return Err(TooComplex::Bytes);
        }
        Ok(())
    }
}

/// jj's `MergedTree::merge` of `terms`, which are added and removed in turn.
pub async fn merge_terms(
    repo: &dyn Repo,
    terms: impl Into<Vec<(MergedTree, String)>>,
) -> BackendResult<MergedTree> {
    let terms = terms.into();
    let project = project_of(repo)?;
    let mut count = Terms::new(project.limits());
    for term in &terms {
        count.add(term)?;
    }
    job::count_reads(job::Reads::Merge);
    resolve(MergedTree::merge_no_resolve(Merge::from_vec(terms))).await
}

/// jj's `CommitRewriter::rebase`: `old` with its changes on `parents`, not yet written.
pub async fn rebase<'r>(
    repo: &'r mut MutableRepo,
    old: &Commit,
    parents: Vec<CommitId>,
) -> BackendResult<CommitBuilder<'r>> {
    let old_parents = old.parents().await?;
    let mut new_parents = Vec::with_capacity(parents.len());
    for id in &parents {
        new_parents.push(repo.store().get_commit_async(id).await?);
    }
    let same =
        (old_parents.iter().map(Commit::tree_ids)).eq(new_parents.iter().map(Commit::tree_ids));
    let tree = if same {
        if old.description().is_empty() {
            // jj may merge the old parents itself, to tell whether the commit is empty.
            merge_commit_trees(repo, &old_parents).await?;
        }
        old.tree()
    } else {
        let new_base = merge_commit_trees(repo, &new_parents).await?;
        let old_base = merge_commit_trees(repo, &old_parents).await?;
        let labels =
            [&new_parents, &old_parents].map(|parents| conflict_label_for_commits(parents));
        let [onto, from] = labels;
        merge_terms(
            repo,
            [
                (new_base, format!("{onto} (rebase destination)")),
                (old_base, format!("{from} (parents of rebased revision)")),
                (
                    old.tree(),
                    format!("{} (rebased revision)", old.conflict_label()),
                ),
            ],
        )
        .await?
    };
    Ok(repo.rewrite_commit(old).set_parents(parents).set_tree(tree))
}

/// jj's `rebase_to_dest_parent` of one commit: the tree of `source` with its changes on the
/// parents of `destination`.
pub async fn rebase_to_dest_parent(
    repo: &dyn Repo,
    source: &Commit,
    destination: &Commit,
) -> BackendResult<MergedTree> {
    if source.parent_ids() == destination.parent_ids() {
        return Ok(source.tree());
    }
    let new_base = parent_tree(repo, destination).await?;
    let old_base = parent_tree(repo, source).await?;
    let (onto, from) = (
        destination.parents_conflict_label().await?,
        source.parents_conflict_label().await?,
    );
    merge_terms(
        repo,
        [
            (new_base, format!("{onto} (new parents)")),
            (old_base, format!("{from} (original parents)")),
            (
                source.tree(),
                format!("{} (original revision)", source.conflict_label()),
            ),
        ],
    )
    .await
}

/// The commit in the history of `target` that has the change of `commit` with the same content:
/// its tree is what `commit` would give on its parents. `None` also if `commit` builds on it, and
/// so says something else.
///
/// jj's `find_duplicate_divergent_commits`, by which `jj rebase` leaves out what the destination has
/// already, for one commit.
pub async fn landed(
    repo: &ReadonlyRepo,
    target: &CommitId,
    commit: &Commit,
) -> BackendResult<Option<Commit>> {
    let failed = |err: IndexError| BackendError::Other(err.into());
    let versions = repo.resolve_change_id(commit.change_id()).map_err(failed)?;
    let versions = versions.and_then(ResolvedChangeTargets::into_visible);
    let index = repo.index();
    for id in versions.unwrap_or_default() {
        job::check().map_err(|err| BackendError::Other(err.into()))?;
        if !index.is_ancestor(&id, target).await.map_err(failed)?
            || index.is_ancestor(&id, commit.id()).await.map_err(failed)?
        {
            continue;
        }
        let version = repo.store().get_commit_async(&id).await?;
        let tree = rebase_to_dest_parent(repo, commit, &version).await?;
        if tree.tree_ids() == version.tree_ids() {
            return Ok(Some(version));
        }
    }
    Ok(None)
}

/// Fails with [`TooComplex`] if merging `commits` passes a limit before any file is read.
async fn check(repo: &dyn Repo, commits: &[Commit]) -> BackendResult<()> {
    if commits.len() > 1 {
        terms(repo, commits).await?;
    }
    Ok(())
}

/// Which of the commits `ids` have parents that the server does not merge. All of them together may
/// walk as much of the history as one merge; those left over then count as too complex.
pub async fn too_complex(repo: &dyn Repo, ids: &[CommitId]) -> BackendResult<Vec<bool>> {
    let steps = project_of(repo)?.limits().max_merge_steps;
    let mut found = Vec::with_capacity(ids.len());
    let before = job::merge_steps();
    for id in ids {
        let commit = repo.store().get_commit_async(id).await?;
        if commit.parent_ids().len() < 2 {
            found.push(false);
            continue;
        }
        if job::merge_steps() - before > steps {
            found.push(true);
            continue;
        }
        found.push(match check(repo, &commit.parents().await?).await {
            Ok(()) => false,
            Err(err) if TooComplex::of(&err).is_some() => true,
            Err(err) => return Err(err),
        });
    }
    Ok(found)
}

/// The commits whose trees merge `ids`: jj's `find_recursive_merge_commits`, with an odd number of
/// terms, which are added and removed in turn.
async fn plan(
    repo: &dyn Repo,
    project: &Project,
    ids: &[CommitId],
) -> BackendResult<Vec<CommitId>> {
    loop {
        let mut nodes = Nodes::load(repo, project, ids).await?;
        // A prune replaced the graph meanwhile, which gives every commit another number.
        if let Some(plan) = Plan::new(repo, project, &mut nodes).run(ids)? {
            return Ok(plan);
        }
        job::check().map_err(|err| BackendError::Other(err.into()))?;
    }
}

/// A commit in [`Nodes`]: its number in the graph, or [`NEW`] and its place among the new ones.
/// Every parent has a lower number than its children.
type Node = NodeIndex;

/// Marks a commit that the job wrote, which the graph of the project doesn't have.
const NEW: Node = 1 << 31;

/// The commits that the running job wrote, by the numbers they have in a [`Plan`].
#[derive(Default)]
pub struct NewCommits {
    /// The graph that the parents are numbers of.
    graph: u64,
    index: HashMap<CommitId, Node>,
    ids: Vec<CommitId>,
    parents: Vec<Vec<Node>>,
}

/// The numbers of commits: those of the graph, and the new ones of the job.
struct Nodes {
    graph: u64,
    new: Rc<std::cell::RefCell<NewCommits>>,
}

impl Nodes {
    /// Numbers those of `ids` that the job wrote, and the ones below them.
    async fn load(repo: &dyn Repo, project: &Project, ids: &[CommitId]) -> BackendResult<Self> {
        let graph = project.with_graph(CommitGraph::identity);
        let new = job::new_commits();
        if new.borrow().graph != graph {
            *new.borrow_mut() = NewCommits {
                graph,
                ..NewCommits::default()
            };
        }
        let number = |id: &CommitId| -> Option<Node> {
            (new.borrow().index.get(id).copied())
                .or_else(|| project.with_graph(|graph| graph.lookup(id.as_bytes())))
        };
        let mut todo: Vec<CommitId> = ids.iter().rev().cloned().collect();
        while let Some(id) = todo.last() {
            if number(id).is_some() {
                todo.pop();
                continue;
            }
            let commit = repo.store().get_commit_async(id).await?;
            let parents: Vec<Option<Node>> = commit.parent_ids().iter().map(&number).collect();
            let missing = commit.parent_ids().iter().zip(&parents);
            let before = todo.len();
            todo.extend(
                missing
                    .filter(|(_, node)| node.is_none())
                    .map(|(id, _)| id.clone()),
            );
            if todo.len() > before {
                continue;
            }
            let id = todo.pop().expect("the last one");
            let mut new = new.borrow_mut();
            let node = NEW | new.ids.len() as Node;
            new.index.insert(id.clone(), node);
            new.ids.push(id);
            new.parents.push(parents.into_iter().flatten().collect());
        }
        Ok(Self { graph, new })
    }
}

/// The steps of finding the terms of one merge.
struct Plan<'a> {
    repo: &'a dyn Repo,
    project: &'a Project,
    nodes: &'a mut Nodes,
    /// Commits looked at so far.
    steps: usize,
    /// The terms of the merges done, by the commits they merge.
    done: HashMap<Vec<Node>, Rc<[Node]>>,
}

/// A merge of `ids` whose first `next` commits are in `terms`.
struct Level {
    ids: Vec<Node>,
    next: usize,
    terms: Vec<Node>,
}

impl Level {
    fn new(ids: Vec<Node>) -> Self {
        Self {
            next: 1,
            terms: vec![ids[0]],
            ids,
        }
    }
}

impl<'a> Plan<'a> {
    fn new(repo: &'a dyn Repo, project: &'a Project, nodes: &'a mut Nodes) -> Self {
        Self {
            repo,
            project,
            nodes,
            steps: 0,
            done: HashMap::new(),
        }
    }

    /// The terms of the merge of `ids`; `None` if the graph was replaced.
    fn run(mut self, ids: &[CommitId]) -> BackendResult<Option<Vec<CommitId>>> {
        let result = self.terms(ids);
        job::add_merge_steps(self.steps);
        result
    }

    fn terms(&mut self, ids: &[CommitId]) -> BackendResult<Option<Vec<CommitId>>> {
        if ids.is_empty() {
            return Ok(Some(vec![self.repo.store().root_commit_id().clone()]));
        }
        let Some(ids) = self.with_graph(|graph, new| {
            (ids.iter())
                .map(|id| {
                    new.index
                        .get(id)
                        .copied()
                        .or_else(|| graph.lookup(id.as_bytes()))
                })
                .collect::<Option<Vec<Node>>>()
        }) else {
            return Ok(None);
        };
        // A commit of an operation that a prune dropped.
        let ids = ids.ok_or_else(|| BackendError::Other("a commit is gone".into()))?;
        let mut levels = vec![Level::new(ids)];
        loop {
            let level = levels.last_mut().expect("a merge in progress");
            let Some(&other) = level.ids.get(level.next) else {
                let level = levels.pop().expect("the last one");
                if levels.is_empty() {
                    return Ok(self.commit_ids(&level.terms));
                }
                self.done.insert(level.ids, level.terms.into());
                // The level below asks for it again.
                continue;
            };
            job::check().map_err(|err| BackendError::Other(err.into()))?;
            let (ids, next) = (level.ids.clone(), level.next);
            let Some(ancestors) = self.common_ancestors(&ids[..next], other)? else {
                return Ok(None);
            };
            let removed: Rc<[Node]> = match ancestors.as_slice() {
                [] => [0].into(),
                [ancestor] => [*ancestor].into(),
                _ => match self.done.get(&ancestors) {
                    Some(terms) => terms.clone(),
                    None => {
                        levels.push(Level::new(ancestors));
                        continue;
                    }
                },
            };
            let level = levels.last_mut().expect("still in progress");
            self.steps += removed.len();
            if self.steps > self.project.limits().max_merge_steps {
                return Err(TooComplex::History.into());
            }
            if level.terms.len() + removed.len() + 1 > self.project.limits().max_merge_terms {
                return Err(TooComplex::Terms.into());
            }
            // As `Merge::flatten` inserts a removed merge: its first term goes last, and the others
            // change places in pairs.
            for pair in removed[1..].chunks_exact(2) {
                level.terms.extend([pair[1], pair[0]]);
            }
            level.terms.extend([removed[0], other]);
            level.next += 1;
        }
    }

    /// The best common ancestors of `ids` and `other`, in the order of jj's index.
    fn common_ancestors(&mut self, ids: &[Node], other: Node) -> BackendResult<Option<Vec<Node>>> {
        let limit = self.project.limits().max_merge_steps;
        let mut steps = self.steps;
        let found = self.with_graph(|graph, new| {
            let mut walk = Walk {
                graph,
                new,
                steps: &mut steps,
                limit,
            };
            walk.common_ancestors(ids, other)
        });
        self.steps = steps;
        let Some(mut found) = found.transpose()? else {
            return Ok(None);
        };
        if found.len() > 1 {
            // Their order decides the order of the terms. jj's index has its own numbers.
            let Some(ids) = self.commit_ids(&found) else {
                return Ok(None);
            };
            let sorted = (self.repo.index().heads(&mut ids.iter()).now_or_never())
                .expect("the index of the server answers at once")
                .map_err(|err| BackendError::Other(err.into()))?;
            let nodes: HashMap<&CommitId, Node> = ids.iter().zip(found.iter().copied()).collect();
            found = sorted
                .iter()
                .filter_map(|id| nodes.get(id).copied())
                .collect();
        }
        Ok(Some(found))
    }

    fn commit_ids(&self, nodes: &[Node]) -> Option<Vec<CommitId>> {
        self.with_graph(|graph, new| {
            let id = |&node: &Node| match node & NEW {
                0 => CommitId::from_bytes(graph.id(node)),
                _ => new.ids[(node & !NEW) as usize].clone(),
            };
            nodes.iter().map(id).collect()
        })
    }

    /// Reads the graph that the numbers belong to; `None` if it was replaced.
    fn with_graph<T>(&self, read: impl FnOnce(&CommitGraph, &NewCommits) -> T) -> Option<T> {
        self.project.with_graph(|graph| {
            (graph.identity() == self.nodes.graph).then(|| read(graph, &self.nodes.new.borrow()))
        })
    }
}

/// A walk through the history that counts its steps.
struct Walk<'a> {
    graph: &'a CommitGraph,
    new: &'a NewCommits,
    steps: &'a mut usize,
    limit: usize,
}

impl Walk<'_> {
    fn step(&mut self, count: usize) -> Result<(), TooComplex> {
        *self.steps += count;
        if *self.steps > self.limit {
            return Err(TooComplex::History);
        }
        Ok(())
    }

    /// Replaces the highest commit of `heap` with its parents from `lowest` on.
    fn descend(&mut self, heap: &mut BinaryHeap<Node>, lowest: Node) -> Result<(), TooComplex> {
        let Some(top) = heap.pop() else {
            return Ok(());
        };
        while heap.peek() == Some(&top) {
            heap.pop();
        }
        let parents = match top & NEW {
            0 => self.graph.parent_nodes(top),
            _ => &self.new.parents[(top & !NEW) as usize],
        };
        self.step(parents.len() + 1)?;
        heap.extend(parents.iter().copied().filter(|&parent| parent >= lowest));
        Ok(())
    }

    /// The common ancestors of `ids` and `other` that are no ancestors of others, from the highest
    /// number down.
    fn common_ancestors(&mut self, ids: &[Node], other: Node) -> Result<Vec<Node>, TooComplex> {
        self.step(ids.len() + 1)?;
        let mut left = BinaryHeap::from(ids.to_vec());
        let mut right = BinaryHeap::from([other]);
        let mut common = Vec::new();
        while let (Some(&a), Some(&b)) = (left.peek(), right.peek()) {
            if a > b {
                self.descend(&mut left, 0)?;
            } else if a < b {
                self.descend(&mut right, 0)?;
            } else {
                common.push(a);
                for heap in [&mut left, &mut right] {
                    while heap.peek() == Some(&a) {
                        heap.pop();
                    }
                }
            }
        }
        let Some(&lowest) = common.last().filter(|_| common.len() > 1) else {
            return Ok(common);
        };
        // Leaves out the ancestors of those kept so far.
        let mut heads = Vec::new();
        let mut below = BinaryHeap::new();
        for candidate in common {
            while below.peek().is_some_and(|&node| node > candidate) {
                self.descend(&mut below, lowest)?;
            }
            if below.peek() != Some(&candidate) {
                heads.push(candidate);
            }
            below.push(candidate);
        }
        Ok(heads)
    }
}

/// The commits that change a path of `files`, as jj's filter finds them, but bounded ([`guard`]).
pub fn changes(
    repo: &Arc<ReadonlyRepo>,
    files: FilesetExpression,
) -> Arc<ResolvedRevsetExpression> {
    guarded(repo, RevsetFilterPredicate::File(files), Arc::default())
}

/// Like [`changes`]; sets `complex` when it meets a merge that is too complex.
pub fn changes_noting_complex(
    repo: &Arc<ReadonlyRepo>,
    files: FilesetExpression,
    complex: Arc<AtomicBool>,
) -> Arc<ResolvedRevsetExpression> {
    guarded(repo, RevsetFilterPredicate::File(files), complex)
}

/// `expression` with bounded filters in place of those of jj that merge the parents of a commit.
///
/// A merge that is too complex counts as changing a path if its version differs from that of every
/// parent, which is how Git picks the commits of a path. No line search finds it.
pub fn guard(
    repo: &Arc<ReadonlyRepo>,
    expression: &Arc<ResolvedRevsetExpression>,
) -> Arc<ResolvedRevsetExpression> {
    use RevsetExpression as E;
    let inner = |expression| guard(repo, expression);
    Arc::new(match expression.as_ref() {
        E::Filter(
            predicate @ (RevsetFilterPredicate::File(_) | RevsetFilterPredicate::DiffLines { .. }),
        ) => {
            return guarded(repo, predicate.clone(), Arc::default());
        }
        E::None
        | E::All
        | E::VisibleHeads
        | E::VisibleHeadsOrReferenced
        | E::Root
        | E::Commits(_)
        | E::Forks
        | E::Divergent
        | E::Filter(_) => return expression.clone(),
        E::CommitRef(never) => match *never {},
        E::AtOperation { operation, .. } => match *operation {},
        E::Ancestors {
            heads,
            generation,
            parents_range,
        } => E::Ancestors {
            heads: inner(heads),
            generation: generation.clone(),
            parents_range: parents_range.clone(),
        },
        E::Descendants { roots, generation } => E::Descendants {
            roots: inner(roots),
            generation: generation.clone(),
        },
        E::Range {
            roots,
            heads,
            generation,
            parents_range,
        } => E::Range {
            roots: inner(roots),
            heads: inner(heads),
            generation: generation.clone(),
            parents_range: parents_range.clone(),
        },
        E::DagRange { roots, heads } => E::DagRange {
            roots: inner(roots),
            heads: inner(heads),
        },
        E::Reachable { sources, domain } => E::Reachable {
            sources: inner(sources),
            domain: inner(domain),
        },
        E::Heads(of) => E::Heads(inner(of)),
        E::HeadsRange {
            roots,
            heads,
            parents_range,
            filter,
        } => E::HeadsRange {
            roots: inner(roots),
            heads: inner(heads),
            parents_range: parents_range.clone(),
            filter: inner(filter),
        },
        E::Roots(of) => E::Roots(inner(of)),
        E::ForkPoint(of) => E::ForkPoint(few(repo, "fork_point", &inner(of))),
        E::MergePoint(of) => E::MergePoint(few(repo, "merge_point", &inner(of))),
        E::Bisect(of) => E::Bisect(inner(of)),
        E::HasSize { candidates, count } => E::HasSize {
            candidates: inner(candidates),
            count: *count,
        },
        E::Latest { candidates, count } => E::Latest {
            candidates: inner(candidates),
            count: *count,
        },
        E::AsFilter(of) => E::AsFilter(inner(of)),
        E::WithinReference {
            candidates,
            commits,
        } => E::WithinReference {
            candidates: inner(candidates),
            commits: commits.clone(),
        },
        E::WithinVisibility {
            candidates,
            visible_heads,
        } => E::WithinVisibility {
            candidates: inner(candidates),
            visible_heads: visible_heads.clone(),
        },
        E::Coalesce(a, b) => E::Coalesce(inner(a), inner(b)),
        E::Present(of) => E::Present(inner(of)),
        E::NotIn(of) => E::NotIn(inner(of)),
        E::Union(a, b) => E::Union(inner(a), inner(b)),
        E::Intersection(a, b) => E::Intersection(inner(a), inner(b)),
        E::Difference(a, b) => E::Difference(inner(a), inner(b)),
    })
}

/// The commits of `expression`, for a function of jj whose work grows with the square of their
/// number, and which nothing interrupts. More than [`MAX_POINTS`] end the job.
fn few(
    repo: &Arc<ReadonlyRepo>,
    function: &str,
    expression: &Arc<ResolvedRevsetExpression>,
) -> Arc<ResolvedRevsetExpression> {
    let found = expression
        .clone()
        .evaluate(repo.as_ref())
        .and_then(|found| {
            let found = found.stream().take(MAX_POINTS + 1);
            pollster::block_on(found.try_collect::<Vec<CommitId>>())
        });
    match found {
        Ok(ids) if ids.len() <= MAX_POINTS => RevsetExpression::commits(ids),
        Ok(_) => {
            job::fail(ApiError::bad_request(
                "bad_revset",
                format!("{function}() takes up to {MAX_POINTS} commits here"),
            ));
            RevsetExpression::none()
        }
        // The same error comes again when jj evaluates it.
        Err(_) => expression.clone(),
    }
}

/// `predicate`, which merges the parents of a commit, with the limits of this module. An extension
/// can't report an error, so one ends the job ([`job::fail`]).
fn guarded(
    repo: &Arc<ReadonlyRepo>,
    predicate: RevsetFilterPredicate,
    complex: Arc<AtomicBool>,
) -> Arc<ResolvedRevsetExpression> {
    let (files, lines) = match predicate {
        RevsetFilterPredicate::File(files) => (files.to_matcher(), None),
        RevsetFilterPredicate::DiffLines { text, files, side } => {
            (files.to_matcher(), Some((text, side)))
        }
        _ => unreachable!("only filters that merge are guarded"),
    };
    RevsetExpression::filter(RevsetFilterPredicate::Extension(Arc::new(Changes {
        repo: repo.clone(),
        files,
        lines,
        complex,
    })))
}

/// jj's filters `files()` and `diff_lines()`, with the limits of this module.
struct Changes {
    repo: Arc<ReadonlyRepo>,
    files: Box<dyn Matcher>,
    /// The lines to look for in the changes, and on which side.
    lines: Option<(StringExpression, DiffMatchSide)>,
    complex: Arc<AtomicBool>,
}

impl std::fmt::Debug for Changes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Changes")
    }
}

impl RevsetFilterExtension for Changes {
    fn matches_commit(&self, commit: &Commit) -> bool {
        pollster::block_on(async {
            match self.matches(commit).await {
                Err(err) if TooComplex::of(&err).is_some() => {
                    self.complex.store(true, Ordering::Relaxed);
                    match self.lines {
                        None => self.differs(commit).await,
                        Some(_) => Ok(false),
                    }
                }
                matches => matches,
            }
        })
        .unwrap_or_else(|err| {
            job::fail(backend_err(err));
            false
        })
    }
}

impl Changes {
    /// Whether `commit`, which is too complex for [`Changes::matches`], differs from each parent. Where
    /// that is too much work too, only the whole trees tell.
    async fn differs(&self, commit: &Commit) -> BackendResult<bool> {
        match self.differs_from_each_parent(commit).await {
            Err(err) if TooComplex::of(&err).is_some() => {
                let parents = commit.parents().await?;
                let mut parents = parents.iter();
                Ok(parents.all(|parent| parent.tree_ids() != commit.tree_ids()))
            }
            found => found,
        }
    }

    /// jj's `has_diff_from_parent` and `matches_diff_from_parent`.
    async fn matches(&self, commit: &Commit) -> BackendResult<bool> {
        job::check().map_err(|err| BackendError::Other(err.into()))?;
        let parents = commit.parents().await?;
        if let [parent] = parents.as_slice() {
            let unchanged = commit.tree_ids() == parent.tree_ids();
            if unchanged {
                return Ok(false);
            } else if self.lines.is_none()
                && self.files.visit(RepoPath::root()) == Visit::AllRecursively
            {
                return Ok(true);
            }
        }
        let store = self.repo.store();
        job::count_reads(job::Reads::Merge);
        let from = match parents.as_slice() {
            // jj drops the terms of a conflicted parent that cancel each other.
            [parent] => {
                let term = (parent.tree(), parent.conflict_label());
                MergedTree::merge_no_resolve(Merge::resolved(term))
            }
            parents => merge_unresolved(self.repo.as_ref(), parents).await?,
        };
        let to = commit.tree();
        check_width(&from).await?;
        check_width(&to).await?;
        let mut diff = from.diff_stream(&to, self.files.as_ref());
        while let Some(entry) = diff.next().await {
            let mut values = entry.values?;
            values.before = resolve_file_values(store, &entry.path, values.before).await?;
            let found = values.is_changed()
                && match &self.lines {
                    None => true,
                    Some((text, side)) => {
                        job::count_reads(job::Reads::Diff);
                        let before = contents(store, &entry.path, values.before).await?;
                        let after = contents(store, &entry.path, values.after).await?;
                        lines_differ(store, &before, &after, &text.to_matcher(), *side)?
                    }
                };
            if found {
                return Ok(true);
            }
            // The versions of this path are dropped.
            job::count_reads(job::Reads::Merge);
        }
        Ok(false)
    }

    async fn differs_from_each_parent(&self, commit: &Commit) -> BackendResult<bool> {
        job::count_reads(job::Reads::Diff);
        for parent in commit.parents().await? {
            let to = commit.tree();
            let from = parent.tree();
            check_width(&to).await?;
            check_width(&from).await?;
            match from.diff_stream(&to, self.files.as_ref()).next().await {
                Some(entry) => entry.values.map(drop)?,
                None => return Ok(false),
            }
        }
        Ok(true)
    }
}

/// jj's `to_file_content`: what a line search reads of `value`.
async fn contents(
    store: &Arc<Store>,
    path: &RepoPath,
    value: MergedTreeValue,
) -> BackendResult<Merge<BString>> {
    let unlabeled = ConflictLabels::unlabeled();
    Ok(
        match materialize_tree_value(store, path, value, &unlabeled).await? {
            MaterializedTreeValue::File(mut file) => {
                Merge::resolved(file.read_all(path).await?.into())
            }
            MaterializedTreeValue::Symlink { target, .. } => Merge::resolved(target.into()),
            MaterializedTreeValue::FileConflict(file) => file.contents,
            _ => Merge::resolved(BString::default()),
        },
    )
}

/// jj's `diff_match_lines`: whether the lines that `text` matches differ on `side`.
fn lines_differ(
    store: &Store,
    before: &Merge<BString>,
    after: &Merge<BString>,
    text: &StringMatcher,
    side: DiffMatchSide,
) -> BackendResult<bool> {
    if side == DiffMatchSide::Either
        && let (Some(before), Some(after)) = (before.as_resolved(), after.as_resolved())
    {
        return Ok(text.match_lines(before).ne(text.match_lines(after)));
    }
    let project = ShelterBackend::of(store).project()?;
    let limits = project.limits();
    let options = store.merge_options();
    let merged = |versions: &Merge<BString>| -> Result<Merge<BString>, TooComplex> {
        let versions = versions.map(|version| text.match_lines(version).collect::<BString>());
        lines::Work::default().merge(limits, &versions)?;
        Ok(files::merge(&versions, options))
    };
    let (before, after) = (merged(before)?, merged(after)?);
    let mut work = lines::Work::default();
    let mut all = before.iter().chain(after.iter());
    let base = all.next().expect("a merge has terms");
    for version in all {
        work.compare(limits, base, version)?;
    }
    let diff = ContentDiff::by_line(before.iter().chain(after.iter()));
    Ok(
        files::conflict_diff_hunks(diff.hunks(), before.as_slice().len()).any(|hunk| {
            hunk.kind == DiffHunkKind::Different
                && match side {
                    DiffMatchSide::Either => true,
                    DiffMatchSide::Left => hunk.lefts.iter().any(|lines| !lines.is_empty()),
                    DiffMatchSide::Right => hunk.rights.iter().any(|lines| !lines.is_empty()),
                }
        }),
    )
}
