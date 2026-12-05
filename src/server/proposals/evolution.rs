//! The Evolution tab of proposals (P6, contract C8): the matrix of each change across the
//! revisions, and interdiffs between two revisions.
//!
//! Each revision's stack is loaded from its pinned `base_commit_id..head_commit_id`
//! ([`stack::load`]; history is read by commit ID, decision D4). A revision whose stack cannot
//! be read (pruned, or too large) is a column with `available: false` and no cells; the next
//! available revision compares against the last available one.
//!
//! - Rows are the change IDs of every revision, oldest first: a change first seen in a later
//!   revision is placed after the change before it in that revision's stack.
//! - A cell is the change's commit in the revision and its transition from the previous
//!   revision: `new` (absent before), `unchanged` (same commit), `rebased` (the commit is the
//!   previous one rebased onto new parents: same description, and jj's
//!   `rebase_to_dest_parent` of the previous commit onto the new commit's parents gives the new
//!   tree), `auto_rebased` (the same, in a revision the server recorded after a merge),
//!   `rewritten` (anything else), and for a change gone from the stack `merged` (a merged group
//!   holds it) or `abandoned`, in the first revision it is missing from only.
//! - Each column lists the reviews submitted while it was the latest revision.
//! - An interdiff from revision `A` to `B` lists the changes of `B` in stack order, then those
//!   only `A` had. A change in both gets jj's interdiff ([`Snapshot::interdiff`]: `A`'s commit
//!   rebased onto the parents of `B`'s, compared with `B`'s); it is `rebase_only` when that is
//!   empty and the description is unchanged, which `hide_rebase_only` leaves out. A change only
//!   in `B` shows its own diff.

use std::collections::HashSet;

use jj_lib::backend::{ChangeId, CommitId};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::rebase_to_dest_parent;

use super::dto::ProposalRevisionView;
use super::reviews;
use super::service;
use super::stack;
use super::stack::Stack;
use crate::AppState;
use crate::server::entities::{proposal_revision, user};
use crate::server::enums::{ProposalGroupState, ProposalReviewState, ProposalRevisionTrigger};
use crate::server::error::{ApiError, ApiResult};
use crate::server::reads::{CommitSummary, DiffView, diff_view};
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;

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
    /// Its stack could be read; otherwise its cells are empty.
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
    /// `changed`: the interdiff (`from` is the old commit); `added`: the change's own diff.
    pub diff: Option<DiffView>,
}

/// The interdiff between two revisions.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalInterdiff {
    pub from: ProposalRevisionView,
    pub to: ProposalRevisionView,
    pub changes: Vec<InterdiffChange>,
}

/// The stack of a revision; `None` when it cannot be read.
async fn revision_stack(
    snapshot: &Snapshot,
    revision: &proposal_revision::Model,
) -> ApiResult<Option<Stack>> {
    let id = |hex: &str| {
        CommitId::try_from_hex(hex)
            .ok_or_else(|| ApiError::internal(format!("bad commit ID {hex:?} in a revision")))
    };
    let (base, head) = (id(&revision.base_commit_id)?, id(&revision.head_commit_id)?);
    match stack::load(snapshot, &base, &head).await {
        Ok(stack) => Ok(Some(stack)),
        Err(err) if matches!(err.code, "object_not_found" | "stack_too_large") => Ok(None),
        Err(err) => Err(err),
    }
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

/// Whether `new` only rebased `old` (see the module documentation), per pair; and the first
/// description lines of `describe`.
async fn classify(
    snapshot: &Snapshot,
    pairs: Vec<(CommitId, CommitId)>,
    describe: Vec<CommitId>,
) -> ApiResult<(Vec<bool>, Vec<String>)> {
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let timeout = project.limits().revset_timeout;
    job::run(&project.clone(), Some(timeout), move || {
        futures::executor::block_on(async {
            let store = repo.store();
            let mut rebased = Vec::with_capacity(pairs.len());
            for (old, new) in pairs {
                job::check().map_err(|_| ApiError::from(job::JobError::TimedOut))?;
                let old = store.get_commit_async(&old).await.map_err(backend_err)?;
                let new = store.get_commit_async(&new).await.map_err(backend_err)?;
                let only = old.parent_ids() != new.parent_ids()
                    && old.description() == new.description()
                    && rebase_to_dest_parent(repo.as_ref(), &[old], &new)
                        .await
                        .map_err(backend_err)?
                        .tree_ids()
                        == new.tree().tree_ids();
                rebased.push(only);
            }
            let mut descriptions = Vec::with_capacity(describe.len());
            for id in describe {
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
            Ok((rebased, descriptions))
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
    let mut stacks = Vec::with_capacity(revisions.len());
    for revision in &revisions {
        stacks.push(revision_stack(&current.snapshot, revision).await?);
    }
    let merged: HashSet<String> = current
        .groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .filter_map(|group| {
            serde_json::from_value::<Vec<String>>(group.merged_change_ids.clone()?).ok()
        })
        .flatten()
        .collect();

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
                (Some(_), None, Some(_)) if merged.contains(&change.reverse_hex()) => {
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
    let (rebased, descriptions) = classify(&current.snapshot, pairs, latest).await?;
    for ((row, column, auto), only) in pending.into_iter().zip(rebased) {
        if only {
            cells[row][column].transition = Some(if auto {
                EvolutionTransition::AutoRebased
            } else {
                EvolutionTransition::Rebased
            });
        }
    }

    let submitted = reviews::load_reviews(state, &proposal.id, &revisions).await?;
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
    let unavailable = |version: i32| {
        ApiError::conflict(
            "stack_unavailable",
            format!("the stack of revision {version} of proposal #{number} cannot be read"),
        )
    };
    let old_stack = revision_stack(&snapshot, old)
        .await?
        .ok_or_else(|| unavailable(from))?;
    let new_stack = revision_stack(&snapshot, new)
        .await?
        .ok_or_else(|| unavailable(to))?;

    let mut changes = Vec::new();
    let mut seen = HashSet::new();
    for commit in new_stack.commits() {
        let change = &commit.change_id;
        if !seen.insert(change.clone()) {
            continue;
        }
        let Some(new_id) = commit_of(&new_stack, change) else {
            continue;
        };
        let new_info = snapshot.commit(new_id).await?;
        let (status, old_commit_id, diff) = match commit_of(&old_stack, change) {
            None => {
                let diff = snapshot.commit_diff(new_id).await?;
                let view = diff_view(
                    snapshot.op_seq(),
                    None,
                    CommitSummary::from(&new_info),
                    diff,
                );
                (InterdiffStatus::Added, None, Some(view))
            }
            Some(old_id) if old_id == new_id => (InterdiffStatus::Unchanged, Some(old_id), None),
            Some(old_id) => {
                let old_info = snapshot.commit(old_id).await?;
                let diff = snapshot.interdiff(old_id, new_id).await?;
                if diff.changed == 0 && old_info.description == new_info.description {
                    (InterdiffStatus::RebaseOnly, Some(old_id), None)
                } else {
                    let view = diff_view(
                        snapshot.op_seq(),
                        Some(CommitSummary::from(&old_info)),
                        CommitSummary::from(&new_info),
                        diff,
                    );
                    (InterdiffStatus::Changed, Some(old_id), Some(view))
                }
            }
        };
        if hide_rebase_only && status == InterdiffStatus::RebaseOnly {
            continue;
        }
        changes.push(InterdiffChange {
            change_id: change.reverse_hex(),
            old_commit_id: old_commit_id.map(CommitId::hex),
            new_commit_id: Some(new_id.hex()),
            status,
            diff,
        });
    }
    for commit in old_stack.commits() {
        let change = &commit.change_id;
        if !seen.insert(change.clone()) {
            continue;
        }
        changes.push(InterdiffChange {
            change_id: change.reverse_hex(),
            old_commit_id: commit_of(&old_stack, change).map(CommitId::hex),
            new_commit_id: None,
            status: InterdiffStatus::Removed,
            diff: None,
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
    })
}
