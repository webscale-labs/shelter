//! The Evolution tab of proposals: the matrix of each change across the revisions, and
//! interdiffs between two revisions.
//!
//! Each revision's stack is loaded from its pinned `base_commit_id..head_commit_id`
//! ([`stack::load`](super::stack::load); history is read by commit ID, decision D4). A revision
//! whose stack cannot be read (pruned, or too large), or that is older than the newest
//! [`MAX_REQUEST_STACKS`](super::threads::MAX_REQUEST_STACKS) revisions, or than those that fill
//! [`MAX_CELLS`], is `available: false` and no column of the matrix; the next available revision
//! compares against the last available one. A request's jj work shares one deadline ([`Budget`]).
//!
//! - Rows are the change IDs of every revision, oldest first: a change first seen in a later
//!   revision is placed after the change before it in that revision's stack.
//! - A cell is the change's commit in the revision and its transition from the previous
//!   revision: `new` (absent before), `unchanged` (same commit), `rebased` (the commit is the
//!   previous one rebased onto new parents: same description, and jj's
//!   `rebase_to_dest_parent` of the previous commit onto the new commit's parents gives the new
//!   tree), `auto_rebased` (the same, in a revision the server recorded after a merge),
//!   `rewritten` (anything else), and for a change gone from the stack `merged` (a group that
//!   had merged by the revision's operation holds it, or the target of the revision has its commit,
//!   such as from another proposal) or `abandoned`, in the first revision it
//!   is missing from only.
//! - Each column lists the reviews submitted while it was the latest revision.
//! - An interdiff from revision `A` to `B` lists the changes of `B` in stack order, then those
//!   only `A` had. A change in both is `rebase_only` when its description is unchanged and
//!   `rebase_to_dest_parent` of `A`'s commit onto the parents of `B`'s gives exactly `B`'s tree
//!   (compared by tree ID, never by a diff that may be cut short), which `hide_rebase_only`
//!   leaves out; otherwise it is `changed` with jj's interdiff ([`Snapshot::interdiff`]: `A`'s
//!   commit rebased onto the parents of `B`'s, compared with `B`'s), whose own `truncated` says
//!   when it is incomplete. A change only in `B` shows its own diff. At most
//!   [`MAX_INTERDIFF_DIFFS`] diffs are computed, and none once their patches fill
//!   [`Limits::max_diff_bytes`](crate::server::project::Limits::max_diff_bytes); changes past them, or past the deadline, have
//!   no diff and the interdiff is `truncated`.

use std::collections::{HashMap, HashSet};

use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;

use super::dto::ProposalRevisionView;
use super::reviews;
use super::rows;
use super::service;
use super::stack;
use super::stack::{Stack, StackCommit};
use super::threads::{Budget, timed_out};
use crate::AppState;
use crate::server::entities::{proposal_revision, user};
use crate::server::enums::{ProposalGroupState, ProposalReviewState, ProposalRevisionTrigger};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads::{CommitSummary, DiffView, diff_view};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::merges::{self, TooComplex};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;

/// Most cells of a matrix of more than two revisions: 64 revisions of about 300 changes, or 10 of
/// 2,000.
pub const MAX_CELLS: usize = 20_000;
/// Most diffs one interdiff computes.
pub const MAX_INTERDIFF_DIFFS: usize = 100;

/// How a change moved from one revision to the next.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvolutionTransition {
    New,
    Unchanged,
    Rebased,
    AutoRebased,
    Rewritten,
    Merged,
    Abandoned,
}

/// A change in one revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvolutionCell {
    /// The change's commit; none when the revision does not hold the change.
    pub commit_id: Option<String>,
    /// None when the change is in neither this revision nor the one before.
    pub transition: Option<EvolutionTransition>,
}

/// A row of the matrix.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvolutionChange {
    pub change_id: String,
    /// The first line of the description of the change's latest commit.
    pub description: String,
    /// One cell per available revision, in the order of [`ProposalEvolution::revisions`].
    pub cells: Vec<EvolutionCell>,
}

/// A review in the summary of a revision.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvolutionReview {
    pub id: String,
    pub author: String,
    pub state: ProposalReviewState,
    pub group_id: Option<String>,
}

/// A column of the matrix.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvolutionRevision {
    pub revision: ProposalRevisionView,
    /// Its stack was read; otherwise (pruned, too large, or older than the revisions one
    /// request reads) the matrix leaves it out.
    pub available: bool,
    /// Reviews submitted while it was the latest revision.
    pub reviews: Vec<EvolutionReview>,
}

/// The Evolution matrix of a proposal.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalEvolution {
    /// Oldest first.
    pub revisions: Vec<EvolutionRevision>,
    /// Oldest first.
    pub changes: Vec<EvolutionChange>,
}

/// How a change differs between the two revisions of an interdiff.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterdiffStatus {
    /// Only the newer revision has it.
    Added,
    /// Only the older revision has it.
    Removed,
    /// Same commit.
    Unchanged,
    /// Rebased onto new parents, nothing else.
    RebaseOnly,
    /// Its own changes or its description differ.
    Changed,
}

/// One change of an interdiff.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterdiffChange {
    pub change_id: String,
    pub old_commit_id: Option<String>,
    pub new_commit_id: Option<String>,
    pub status: InterdiffStatus,
    /// `changed`: the interdiff (`from` is the old commit); `added`: the change's own diff. None
    /// for those too when the interdiff is `truncated`.
    pub diff: Option<DiffView>,
}

/// The interdiff between two revisions.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalInterdiff {
    pub from: ProposalRevisionView,
    pub to: ProposalRevisionView,
    pub changes: Vec<InterdiffChange>,
    /// Some `added` or `changed` changes have no diff: the request ran out of diffs
    /// ([`MAX_INTERDIFF_DIFFS`]) or time.
    pub truncated: bool,
}

/// The stack of a revision within `budget`; `None` when it cannot be read.
async fn revision_stack(
    budget: &Budget,
    snapshot: &Snapshot,
    revision: &proposal_revision::Model,
) -> ApiResult<Option<Stack>> {
    let base = rows::commit_id(&revision.base_commit_id)?;
    let head = rows::commit_id(&revision.head_commit_id)?;
    budget.stack(snapshot, &base, &head).await
}

/// How the new commit of a pair relates to the old one.
#[derive(Clone, Copy, Debug)]
struct Relation {
    /// The parents differ.
    moved: bool,
    /// The description is the same, and the old commit rebased onto the new one's parents has
    /// the new one's tree.
    same: bool,
}

/// The [`Relation`] of each `(old, new)` pair, and the first description lines of `describe`,
/// in one job.
async fn classify(
    snapshot: &Snapshot,
    pairs: Vec<(CommitId, CommitId)>,
    describe: Vec<CommitId>,
) -> ApiResult<(Vec<Relation>, Vec<String>)> {
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let timeout = project.limits().revset_timeout;
    job::run(&project.clone(), Some(timeout), move || {
        futures::executor::block_on(async {
            let store = repo.store();
            let mut relations = Vec::with_capacity(pairs.len());
            for (old, new) in pairs {
                job::check()?;
                let old = store.get_commit_async(&old).await.map_err(backend_err)?;
                let new = store.get_commit_async(&new).await.map_err(backend_err)?;
                let moved = old.parent_ids() != new.parent_ids();
                let same = old.description() == new.description()
                    && match merges::rebase_to_dest_parent(repo.as_ref(), &old, &new).await {
                        // Nobody can tell, so it counts as changed.
                        Err(err) if TooComplex::of(&err).is_some() => false,
                        rebased => {
                            let rebased = rebased.map_err(backend_err)?;
                            rebased.tree_ids() == new.tree().tree_ids()
                        }
                    };
                relations.push(Relation { moved, same });
            }
            let mut descriptions = Vec::with_capacity(describe.len());
            for id in describe {
                job::check()?;
                let commit = store.get_commit_async(&id).await.map_err(backend_err)?;
                descriptions.push(service::first_line(commit.description()));
            }
            Ok((relations, descriptions))
        })
    })
    .await
}

/// A revision whose stack was read.
struct Column {
    stack: Stack,
    /// The server recorded it after a merge.
    auto: bool,
    /// The changes that had landed by then, among those that the revision before it holds.
    landed: HashSet<ChangeId>,
}

/// The rows and cells of the matrix, before the commits are compared.
struct Matrix {
    order: Vec<ChangeId>,
    cells: Vec<Vec<EvolutionCell>>,
    /// The old and new commit of each cell in `pending`, which has its row, its column, and
    /// whether the server recorded that.
    pairs: Vec<(CommitId, CommitId)>,
    pending: Vec<(usize, usize, bool)>,
    /// The latest commit of each row.
    latest: Vec<CommitId>,
}

/// The changes of the `columns`, oldest first: a new change goes after the change before it in its
/// stack, or before the first known change after it when it leads the stack.
fn rows_of(columns: &[Column]) -> Vec<ChangeId> {
    // A circular list that starts at the placeholder 0: the rows by index, with their neighbours.
    let mut rows: Vec<Option<&ChangeId>> = vec![None];
    let (mut next, mut previous) = (vec![0], vec![0]);
    let mut index: HashMap<&ChangeId, usize> = HashMap::new();
    let mut insert =
        |after: usize, change, index: &mut HashMap<_, _>, previous: &mut Vec<usize>| {
            let (row, before) = (rows.len(), next[after]);
            rows.push(Some(change));
            next.push(before);
            previous.push(after);
            next[after] = row;
            previous[before] = row;
            index.insert(change, row);
            row
        };
    for column in columns {
        let mut seen = HashSet::new();
        let mut leading: Vec<&ChangeId> = Vec::new();
        let mut after: Option<usize> = None;
        for commit in column.stack.commits() {
            let change = &commit.change_id;
            if !seen.insert(change) {
                continue;
            }
            if let Some(&known) = index.get(change) {
                let mut at = previous[known];
                for change in leading.drain(..) {
                    at = insert(at, change, &mut index, &mut previous);
                }
                after = Some(known);
            } else if let Some(at) = after {
                after = Some(insert(at, change, &mut index, &mut previous));
            } else {
                leading.push(change);
            }
        }
        let mut at = previous[0];
        for change in leading {
            at = insert(at, change, &mut index, &mut previous);
        }
    }
    let mut order = Vec::with_capacity(rows.len());
    let mut at = next[0];
    while let Some(change) = rows[at] {
        order.push(change.clone());
        at = next[at];
    }
    order
}

/// The matrix of `columns`, oldest first.
fn matrix(columns: &[Column]) -> Matrix {
    let order = rows_of(columns);
    let mut cells = Vec::with_capacity(order.len());
    let mut pairs = Vec::new();
    let mut pending = Vec::new();
    let mut latest = Vec::with_capacity(order.len());
    for (row, change) in order.iter().enumerate() {
        let mut before: Option<&CommitId> = None;
        let mut last = None;
        let mut transitions = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let now = column.stack.commit_of(change);
            let transition = match (now, before) {
                (None, None) => None,
                (Some(_), None) => Some(EvolutionTransition::New),
                (Some(now), Some(before)) if now == before => Some(EvolutionTransition::Unchanged),
                (Some(now), Some(before)) => {
                    pending.push((row, index, column.auto));
                    pairs.push((before.clone(), now.clone()));
                    Some(EvolutionTransition::Rewritten)
                }
                (None, Some(_)) if column.landed.contains(change) => {
                    Some(EvolutionTransition::Merged)
                }
                (None, Some(_)) => Some(EvolutionTransition::Abandoned),
            };
            transitions.push(EvolutionCell {
                commit_id: now.map(CommitId::hex),
                transition,
            });
            before = now;
            last = now.or(last);
        }
        cells.push(transitions);
        latest.extend(last.cloned());
    }
    Matrix {
        order,
        cells,
        pairs,
        pending,
        latest,
    }
}

/// The Evolution matrix of proposal `#number` (see the module documentation).
pub async fn evolution(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
) -> ApiResult<ProposalEvolution> {
    let current = service::current(state, caller, path, number).await?;
    let proposal = &current.row.proposal;
    let revisions = rows::revisions(&state.db, &proposal.id).await?;
    let mut budget = Budget::new(&current.snapshot);
    // The newest revisions' stacks, as far as the budget and the matrix go.
    let mut stacks: Vec<Option<Stack>> = Vec::with_capacity(revisions.len());
    let mut known: HashSet<ChangeId> = HashSet::new();
    let mut columns = 0;
    let mut full = false;
    for revision in revisions.iter().rev() {
        let mut stack = if !full && budget.take_stack() {
            revision_stack(&budget, &current.snapshot, revision).await?
        } else {
            None
        };
        if let Some(found) = &stack {
            let changes = found.commits().iter().map(|commit| &commit.change_id);
            let new: HashSet<&ChangeId> = changes.filter(|id| !known.contains(*id)).collect();
            full = columns >= 2 && (known.len() + new.len()) * (columns + 1) > MAX_CELLS;
            if full {
                stack = None;
            } else {
                let new: Vec<ChangeId> = new.into_iter().cloned().collect();
                known.extend(new);
                columns += 1;
            }
        }
        stacks.push(stack);
    }
    stacks.reverse();
    let available: Vec<bool> = stacks.iter().map(Option::is_some).collect();
    // The change IDs of each merged group, with the operation that merged it.
    let merged: Vec<(i64, HashSet<ChangeId>)> = current
        .groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .filter_map(|group| {
            let ids = serde_json::from_value::<Vec<String>>(group.merged_change_ids.clone()?);
            let ids = ids.ok()?;
            let ids = ids.iter().filter_map(|id| rows::change_id(id));
            Some((group.merged_op_seq?, ids.collect()))
        })
        .collect();
    let mut revisions_read: Vec<Column> = Vec::with_capacity(columns);
    for (revision, stack) in revisions.iter().zip(stacks) {
        let Some(stack) = stack else { continue };
        let mut landed: HashSet<ChangeId> = HashSet::new();
        for (_, changes) in merged.iter().filter(|(at, _)| *at <= revision.op_seq) {
            landed.extend(changes.iter().cloned());
        }
        if let Some(before) = revisions_read.last() {
            let gone: Vec<&StackCommit> = (before.stack.commits().iter())
                .filter(|commit| stack.commit_of(&commit.change_id).is_none())
                .filter(|commit| !landed.contains(&commit.change_id))
                .collect();
            if !gone.is_empty() {
                let ids = (before.stack.commits().iter())
                    .map(|commit| commit.commit_id.clone())
                    .collect();
                let project = current.snapshot.project();
                let found = budget.run(stack::on_target(project, stack.base(), ids));
                let found = found.await?;
                let elsewhere = gone.iter().filter(|gone| found.contains(&gone.commit_id));
                landed.extend(elsewhere.map(|commit| commit.change_id.clone()));
            }
        }
        revisions_read.push(Column {
            stack,
            auto: revision.trigger == ProposalRevisionTrigger::GroupMerged,
            landed,
        });
    }
    let Matrix {
        order,
        mut cells,
        pairs,
        pending,
        latest,
    } = tokio::task::spawn_blocking(move || matrix(&revisions_read))
        .await
        .map_err(ApiError::internal)?;
    let (relations, descriptions) = budget
        .run(classify(&current.snapshot, pairs, latest))
        .await?;
    for ((row, column, auto), relation) in pending.into_iter().zip(relations) {
        if relation.moved && relation.same {
            cells[row][column].transition = Some(if auto {
                EvolutionTransition::AutoRebased
            } else {
                EvolutionTransition::Rebased
            });
        }
    }

    let submitted = reviews::load_reviews(state, proposal, &revisions, None, false).await?;
    let names = service::usernames(
        state,
        revisions
            .iter()
            .filter_map(|revision| revision.actor_id.clone()),
    )
    .await?;
    let columns = revisions
        .iter()
        .zip(available)
        .map(|(revision, available)| EvolutionRevision {
            revision: ProposalRevisionView::of(revision, &names),
            available,
            reviews: submitted
                .iter()
                .filter(|review| review.revision == Some(i64::from(revision.version)))
                .map(|review| EvolutionReview {
                    id: review.id.clone(),
                    author: review.author.clone(),
                    state: review.state,
                    group_id: review.group_id.clone(),
                })
                .collect(),
        })
        .collect();
    let changes = order
        .iter()
        .zip(cells)
        .zip(descriptions)
        .map(|((change, cells), description)| EvolutionChange {
            change_id: change.reverse_hex(),
            description,
            cells,
        })
        .collect();
    Ok(ProposalEvolution {
        revisions: columns,
        changes,
    })
}

fn revision_not_found(number: i32, version: i32) -> ApiError {
    ApiError::not_found(
        "revision_not_found",
        format!("proposal #{number} has no revision {version}"),
    )
}

/// One change of an interdiff before its diff.
enum Entry<'a> {
    Added(&'a CommitId),
    Unchanged(&'a CommitId),
    /// The old and new commit, and the index of the pair in the classified pairs.
    Both(&'a CommitId, &'a CommitId, usize),
    Removed(&'a CommitId),
}

/// The diff of an `added` change.
async fn added_diff(snapshot: &Snapshot, new: &CommitId) -> ApiResult<DiffView> {
    let info = snapshot.commit(new).await?;
    let diff = snapshot.commit_diff(new).await;
    diff_view(snapshot.op_seq(), None, CommitSummary::from(&info), diff)
}

/// The interdiff of a `changed` change.
async fn changed_diff(snapshot: &Snapshot, old: &CommitId, new: &CommitId) -> ApiResult<DiffView> {
    let old_info = snapshot.commit(old).await?;
    let new_info = snapshot.commit(new).await?;
    let diff = snapshot.interdiff(old, new).await;
    diff_view(
        snapshot.op_seq(),
        Some(CommitSummary::from(&old_info)),
        CommitSummary::from(&new_info),
        diff,
    )
}

/// The interdiff of proposal `#number` from revision `from` (default: the one before `to`) to
/// revision `to` (default: the latest) (see the module documentation).
pub async fn interdiff(
    state: &AppState,
    path: &ProjectPath,
    number: i32,
    from: Option<i32>,
    to: Option<i32>,
    hide_rebase_only: bool,
) -> ApiResult<ProposalInterdiff> {
    let row = service::find_row(state, path, number).await?;
    let revisions = rows::revisions(&state.db, &row.proposal.id).await?;
    let find = |version: i32| {
        revisions
            .iter()
            .find(|revision| revision.version == version)
            .ok_or_else(|| revision_not_found(number, version))
    };
    let to = match to {
        Some(to) => to,
        None => revisions
            .last()
            .map(|revision| revision.version)
            .ok_or_else(|| revision_not_found(number, 1))?,
    };
    let from = from.unwrap_or((to - 1).max(1));
    let (old, new) = (find(from)?, find(to)?);
    let snapshot = state.registry.snapshot(path).await?;
    let budget = Budget::new(&snapshot);
    let unavailable = |version: i32| {
        ApiError::conflict(
            "stack_unavailable",
            format!("the stack of revision {version} of proposal #{number} cannot be read"),
        )
    };
    let old_stack = revision_stack(&budget, &snapshot, old)
        .await?
        .ok_or_else(|| unavailable(from))?;
    let new_stack = revision_stack(&budget, &snapshot, new)
        .await?
        .ok_or_else(|| unavailable(to))?;

    // The changes of the newer revision in stack order, then those only the older one had.
    let mut entries: Vec<(&ChangeId, Entry)> = Vec::new();
    let mut pairs: Vec<(CommitId, CommitId)> = Vec::new();
    let mut seen = HashSet::new();
    for commit in new_stack.commits().iter().chain(old_stack.commits()) {
        let change = &commit.change_id;
        if !seen.insert(change.clone()) {
            continue;
        }
        let entry = match (old_stack.commit_of(change), new_stack.commit_of(change)) {
            (None, Some(new_id)) => Entry::Added(new_id),
            (Some(old_id), Some(new_id)) if old_id == new_id => Entry::Unchanged(new_id),
            (Some(old_id), Some(new_id)) => {
                pairs.push((old_id.clone(), new_id.clone()));
                Entry::Both(old_id, new_id, pairs.len() - 1)
            }
            (Some(old_id), None) => Entry::Removed(old_id),
            (None, None) => continue,
        };
        entries.push((change, entry));
    }
    let (relations, _) = budget.run(classify(&snapshot, pairs, Vec::new())).await?;

    let mut changes = Vec::new();
    let mut diffs = 0;
    let mut bytes = 0;
    let max_bytes = snapshot.project().limits().max_diff_bytes;
    let mut truncated = false;
    for (change, entry) in entries {
        let (status, old_commit, new_commit) = match entry {
            Entry::Added(new_id) => (InterdiffStatus::Added, None, Some(new_id)),
            Entry::Unchanged(id) => (InterdiffStatus::Unchanged, Some(id), Some(id)),
            Entry::Both(old_id, new_id, index) if relations[index].same => {
                (InterdiffStatus::RebaseOnly, Some(old_id), Some(new_id))
            }
            Entry::Both(old_id, new_id, _) => {
                (InterdiffStatus::Changed, Some(old_id), Some(new_id))
            }
            Entry::Removed(old_id) => (InterdiffStatus::Removed, Some(old_id), None),
        };
        if hide_rebase_only && status == InterdiffStatus::RebaseOnly {
            continue;
        }
        let wanted = match (status, old_commit, new_commit) {
            (InterdiffStatus::Added, _, Some(new_id)) => Some((None, new_id)),
            (InterdiffStatus::Changed, Some(old_id), Some(new_id)) => Some((Some(old_id), new_id)),
            _ => None,
        };
        let mut diff = None;
        if let Some((old_id, new_id)) = wanted {
            if truncated || diffs == MAX_INTERDIFF_DIFFS || bytes >= max_bytes {
                truncated = true;
            } else {
                diffs += 1;
                let computed = match old_id {
                    None => budget.run(added_diff(&snapshot, new_id)).await,
                    Some(old_id) => budget.run(changed_diff(&snapshot, old_id, new_id)).await,
                };
                match computed {
                    Ok(view) => {
                        let patches = view.files.iter().filter_map(|file| file.patch.as_ref());
                        bytes += patches.map(String::len).sum::<usize>();
                        diff = Some(view);
                    }
                    Err(err) if timed_out(&err) => truncated = true,
                    Err(err) => return Err(err),
                }
            }
        }
        changes.push(InterdiffChange {
            change_id: change.reverse_hex(),
            old_commit_id: old_commit.map(CommitId::hex),
            new_commit_id: new_commit.map(CommitId::hex),
            status,
            diff,
        });
    }
    let names = service::usernames(
        state,
        [old, new]
            .into_iter()
            .filter_map(|revision| revision.actor_id.clone()),
    )
    .await?;
    Ok(ProposalInterdiff {
        from: ProposalRevisionView::of(old, &names),
        to: ProposalRevisionView::of(new, &names),
        changes,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::signing::CommitSignature;

    fn column(changes: &[u16]) -> Column {
        let id = |change: &u16| change.to_be_bytes().to_vec();
        let commits: Vec<StackCommit> = (changes.iter().enumerate())
            .map(|(index, change)| StackCommit {
                commit_id: CommitId::new(id(change)),
                change_id: ChangeId::new(id(change)),
                parents: index
                    .checked_sub(1)
                    .map(|parent| CommitId::new(id(&changes[parent])))
                    .into_iter()
                    .collect(),
                conflicted: false,
                signed: false,
                secure_sig: None,
                signature: CommitSignature::Unsigned,
            })
            .collect();
        let head = CommitId::new(id(changes.last().unwrap_or(&0)));
        Column {
            stack: Stack::new(CommitId::new(vec![0]), head, commits),
            auto: false,
            landed: HashSet::new(),
        }
    }

    fn order(columns: &[&[u16]]) -> Vec<u16> {
        let columns: Vec<Column> = columns.iter().map(|changes| column(changes)).collect();
        let rows = rows_of(&columns);
        let number = |change: &ChangeId| u16::from_be_bytes(change.as_bytes().try_into().unwrap());
        rows.iter().map(number).collect()
    }

    #[test]
    fn a_new_change_goes_beside_its_neighbours() {
        assert_eq!(order(&[]), [0u16; 0]);
        assert_eq!(order(&[&[1, 2, 3]]), [1, 2, 3]);
        // After the change before it, or before the first known one.
        assert_eq!(order(&[&[1, 3], &[1, 2, 3, 4]]), [1, 2, 3, 4]);
        assert_eq!(order(&[&[3, 4], &[1, 2, 4]]), [3, 1, 2, 4]);
        // Without a known one, at the end.
        assert_eq!(order(&[&[1, 2], &[5, 6], &[4, 5, 7]]), [1, 2, 4, 5, 7, 6]);
        // A moved change keeps its row.
        assert_eq!(order(&[&[1, 2, 3], &[3, 1, 9]]), [1, 9, 2, 3]);
    }
}
