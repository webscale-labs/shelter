//! The Evolution tab of proposals (P6, contract C8): the matrix of each change across the
//! revisions, and interdiffs between two revisions.
//!
//! Each revision's stack is loaded from its pinned `base_commit_id..head_commit_id`
//! ([`stack::load`](super::stack::load); history is read by commit ID, decision D4). A
//! revision whose stack cannot
//! be read (pruned, or too large), or that is older than the newest
//! [`MAX_REQUEST_STACKS`](super::threads::MAX_REQUEST_STACKS)
//! revisions, is a column with `available: false` and no cells; the next available revision
//! compares against the last available one. A request's jj work shares one deadline
//! ([`Budget`]).
//!
//! - Rows are the change IDs of every revision, oldest first: a change first seen in a later
//!   revision is placed after the change before it in that revision's stack.
//! - A cell is the change's commit in the revision and its transition from the previous
//!   revision: `new` (absent before), `unchanged` (same commit), `rebased` (the commit is the
//!   previous one rebased onto new parents: same description, and jj's
//!   `rebase_to_dest_parent` of the previous commit onto the new commit's parents gives the new
//!   tree), `auto_rebased` (the same, in a revision the server recorded after a merge),
//!   `rewritten` (anything else), and for a change gone from the stack `merged` (a group that
//!   had merged by the revision's operation holds it) or `abandoned`, in the first revision it
//!   is missing from only.
//! - Each column lists the reviews submitted while it was the latest revision.
//! - An interdiff from revision `A` to `B` lists the changes of `B` in stack order, then those
//!   only `A` had. A change in both is `rebase_only` when its description is unchanged and
//!   `rebase_to_dest_parent` of `A`'s commit onto the parents of `B`'s gives exactly `B`'s tree
//!   (compared by tree ID, never by a diff that may be cut short), which `hide_rebase_only`
//!   leaves out; otherwise it is `changed` with jj's interdiff ([`Snapshot::interdiff`]: `A`'s
//!   commit rebased onto the parents of `B`'s, compared with `B`'s), whose own `truncated` says
//!   when it is incomplete. A change only in `B` shows its own diff. At most
//!   [`MAX_INTERDIFF_DIFFS`] diffs are computed; changes past them, or past the deadline, have
//!   no diff and the interdiff is `truncated`.

use std::collections::HashSet;

use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::rebase_to_dest_parent;

use super::dto::ProposalRevisionView;
use super::reviews;
use super::service;
use super::stack::Stack;
use super::threads::{Budget, timed_out};
use crate::AppState;
use crate::server::entities::{proposal_revision, user};
use crate::server::enums::{ProposalGroupState, ProposalReviewState, ProposalRevisionTrigger};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads::{CommitSummary, DiffView, diff_view};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;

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
    /// One cell per revision, in the order of [`ProposalEvolution::revisions`].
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
    /// request reads) its cells are empty.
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
    let id = |hex: &str| {
        CommitId::try_from_hex(hex)
            .ok_or_else(|| ApiError::internal(format!("bad commit ID {hex:?} in a revision")))
    };
    let (base, head) = (id(&revision.base_commit_id)?, id(&revision.head_commit_id)?);
    budget.stack(snapshot, &base, &head).await
}

/// The commit of `change` in `stack` (the newest of a divergent change).
fn commit_of<'a>(stack: &'a Stack, change: &ChangeId) -> Option<&'a CommitId> {
    stack
        .commits()
        .iter()
        .rev()
        .find(|commit| commit.change_id == *change)
        .map(|commit| &commit.commit_id)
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
                job::check().map_err(|_| ApiError::from(job::JobError::TimedOut))?;
                let old = store.get_commit_async(&old).await.map_err(backend_err)?;
                let new = store.get_commit_async(&new).await.map_err(backend_err)?;
                let moved = old.parent_ids() != new.parent_ids();
                let same = old.description() == new.description()
                    && rebase_to_dest_parent(repo.as_ref(), &[old], &new)
                        .await
                        .map_err(backend_err)?
                        .tree_ids()
                        == new.tree().tree_ids();
                relations.push(Relation { moved, same });
            }
            let mut descriptions = Vec::with_capacity(describe.len());
            for id in describe {
                job::check().map_err(|_| ApiError::from(job::JobError::TimedOut))?;
                let commit = store.get_commit_async(&id).await.map_err(backend_err)?;
                descriptions.push(
                    commit
                        .description()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            Ok((relations, descriptions))
        })
    })
    .await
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
    let revisions = reviews::revisions(state, &proposal.id).await?;
    let mut budget = Budget::new(&current.snapshot);
    // The newest revisions' stacks, as far as the budget goes.
    let mut stacks: Vec<Option<Stack>> = Vec::with_capacity(revisions.len());
    for revision in revisions.iter().rev() {
        stacks.push(if budget.take_stack() {
            revision_stack(&budget, &current.snapshot, revision).await?
        } else {
            None
        });
    }
    stacks.reverse();
    // The change IDs of each merged group, with the operation that merged it.
    let merged: Vec<(i64, HashSet<String>)> = current
        .groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .filter_map(|group| {
            let ids = serde_json::from_value::<Vec<String>>(group.merged_change_ids.clone()?);
            Some((group.merged_op_seq?, ids.ok()?.into_iter().collect()))
        })
        .collect();
    let merged_by = |op_seq: i64, change: &ChangeId| {
        let hex = change.reverse_hex();
        merged
            .iter()
            .any(|(merged_at, ids)| *merged_at <= op_seq && ids.contains(&hex))
    };

    // Rows, oldest first: a new change goes after the change before it in its stack, or before
    // the first known change after it when it leads the stack.
    let mut order: Vec<ChangeId> = Vec::new();
    for stack in stacks.iter().flatten() {
        let mut seen = HashSet::new();
        let mut leading: Vec<ChangeId> = Vec::new();
        let mut after: Option<usize> = None;
        for commit in stack.commits() {
            let change = &commit.change_id;
            if !seen.insert(change.clone()) {
                continue;
            }
            if let Some(index) = order.iter().position(|known| known == change) {
                let count = leading.len();
                order.splice(index..index, leading.drain(..));
                after = Some(index + count);
            } else if let Some(index) = after {
                order.insert(index + 1, change.clone());
                after = Some(index + 1);
            } else {
                leading.push(change.clone());
            }
        }
        order.extend(leading);
    }

    // Transitions; pairs to classify in one job.
    let mut cells: Vec<Vec<EvolutionCell>> = vec![Vec::with_capacity(revisions.len()); order.len()];
    let mut pairs: Vec<(CommitId, CommitId)> = Vec::new();
    let mut pending: Vec<(usize, usize, bool)> = Vec::new();
    let mut previous: Option<&Stack> = None;
    for (column, (revision, stack)) in revisions.iter().zip(&stacks).enumerate() {
        let auto = matches!(
            revision.trigger,
            ProposalRevisionTrigger::AutoRebased | ProposalRevisionTrigger::GroupMerged
        );
        for (row, change) in order.iter().enumerate() {
            let now = stack.as_ref().and_then(|stack| commit_of(stack, change));
            let before = previous.and_then(|stack| commit_of(stack, change));
            let transition = match (stack, now, before) {
                (None, _, _) | (Some(_), None, None) => None,
                (Some(_), Some(_), None) => Some(EvolutionTransition::New),
                (Some(_), Some(now), Some(before)) if now == before => {
                    Some(EvolutionTransition::Unchanged)
                }
                (Some(_), Some(now), Some(before)) => {
                    pending.push((row, column, auto));
                    pairs.push((before.clone(), now.clone()));
                    Some(EvolutionTransition::Rewritten)
                }
                (Some(_), None, Some(_)) if merged_by(revision.op_seq, change) => {
                    Some(EvolutionTransition::Merged)
                }
                (Some(_), None, Some(_)) => Some(EvolutionTransition::Abandoned),
            };
            cells[row].push(EvolutionCell {
                commit_id: now.map(CommitId::hex),
                transition,
            });
        }
        if let Some(stack) = stack {
            previous = Some(stack);
        }
    }
    let latest: Vec<CommitId> = order
        .iter()
        .map(|change| {
            stacks
                .iter()
                .rev()
                .flatten()
                .find_map(|stack| commit_of(stack, change))
                .cloned()
                .ok_or_else(|| ApiError::internal("a row without a commit".to_owned()))
        })
        .collect::<ApiResult<_>>()?;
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

    let submitted = reviews::load_reviews(state, proposal, &revisions).await?;
    let names = reviews::usernames(
        state,
        revisions
            .iter()
            .filter_map(|revision| revision.actor_id.clone()),
    )
    .await?;
    let columns = revisions
        .iter()
        .zip(&stacks)
        .map(|(revision, stack)| EvolutionRevision {
            revision: reviews::revision_view(revision, &names),
            available: stack.is_some(),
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
    let diff = snapshot.commit_diff(new).await?;
    Ok(diff_view(
        snapshot.op_seq(),
        None,
        CommitSummary::from(&info),
        diff,
    ))
}

/// The interdiff of a `changed` change.
async fn changed_diff(snapshot: &Snapshot, old: &CommitId, new: &CommitId) -> ApiResult<DiffView> {
    let old_info = snapshot.commit(old).await?;
    let new_info = snapshot.commit(new).await?;
    let diff = snapshot.interdiff(old, new).await?;
    Ok(diff_view(
        snapshot.op_seq(),
        Some(CommitSummary::from(&old_info)),
        CommitSummary::from(&new_info),
        diff,
    ))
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
    let revisions = reviews::revisions(state, &row.proposal.id).await?;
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
    let snapshot = state.registry.snapshot(path, None).await?;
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
        let entry = match (commit_of(&old_stack, change), commit_of(&new_stack, change)) {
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
            if truncated || diffs == MAX_INTERDIFF_DIFFS {
                truncated = true;
            } else {
                diffs += 1;
                let computed = match old_id {
                    None => budget.run(added_diff(&snapshot, new_id)).await,
                    Some(old_id) => budget.run(changed_diff(&snapshot, old_id, new_id)).await,
                };
                match computed {
                    Ok(view) => diff = Some(view),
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
    let names = reviews::usernames(
        state,
        [old, new]
            .into_iter()
            .filter_map(|revision| revision.actor_id.clone()),
    )
    .await?;
    Ok(ProposalInterdiff {
        from: reviews::revision_view(old, &names),
        to: reviews::revision_view(new, &names),
        changes,
        truncated,
    })
}
