//! The stack engine of proposals: Tier 2 choke points, merge groups, cut reconciliation,
//! approvals, and merge gates (`agent-docs/proposals.md`, Section 4, read path).
//!
//! A proposal's stack is `P = base..head`, where `base` is the target bookmark's commit and
//! `head` the source ref's. [`load`] reads it from a [`Snapshot`] as a job under
//! [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout); everything
//! else here is pure over the loaded [`Stack`] and small input structs, so callers feed it from
//! database rows:
//!
//! - [`load`] → [`Stack`]: the commits of `P` parents first ([`StackCommit`]), at most
//!   [`MAX_STACK_COMMITS`]. [`Stack::new`] builds one from commits already in that order.
//!   Commits that a merge landed on the target under other commit IDs are no part of the stack
//!   ([`landed`]), just as if they had landed as they are.
//! - [`Stack::choke_points`] / [`Stack::cut_index`]: where a cut may go, and why a change cannot
//!   be one ([`CutProblem`]).
//! - [`Stack::partition`] → [`Partition`]: the ordered unmerged [`Group`]s of a list of cuts
//!   (boundary change IDs), the tail group last, plus the cuts that do not apply
//!   ([`CutIssue`]).
//! - [`reconcile`]: after a push, snaps each broken cut to the nearest surviving choke point among
//!   its ancestors in the previous stack, or drops it; each [`CutDecision`] is one
//!   `cut_reconciled` event.
//! - [`Stack::draft_changes`] and [`Stack::holds`]: which changes are part of a draft, so that they
//!   stay one in whatever group a moved cut puts them.
//! - [`approvals`]: per group, the users who approve each of its commits. Which of them count
//!   toward the gate (maintainers, the author excluded) is the caller's [`GroupStatus`].
//! - [`gates`] → [`MergeGates`] per group: role, approvals, checks ([`ChecksGate`]: passed,
//!   failed, pending, or missing for the exact candidate; enforced when required and CI exists),
//!   conflicts, verified signatures (after
//!   [`Stack::verify_signatures`]), the dependencies of the whole proposal
//!   ([`DependencyGate`]), next in line, and drafts above. The gate types are wire DTOs
//!   with snake_case names.
//!
//! # Choke points
//!
//! Order `P` parents first, `P[0..n]`, with `P[n-1] = head` (every commit of `P` is an
//! ancestor of `head`, so `head` is the one commit without children in `P`). Section 4 calls
//! `X = P[i]` (`i < n-1`) a valid cut iff (A) every commit of `P` is in `(::X) ∪ (X::)` and
//! (B) no commit of `P \ (::X)` has a parent outside `X::`. That holds iff every commit after
//! `i` has all its parents in `P` at an index of at least `i`, which one backwards pass checks
//! with a suffix minimum of parent indices (a parent outside `P` counts as -∞):
//!
//! - (A ∧ B ⇒ ours) A commit after `i` is not an ancestor of `X`, so by (B) its parents are in
//!   `X::`. Such a parent `p` is in `P`: it is an ancestor of `head`, and not of `base`, or `X`
//!   would be too. Being `X` or a descendant of it, `p` sits at index `i` or later.
//! - (ours ⇒ A ∧ B) By induction over the indices after `i`, each of those commits is in `X::`,
//!   since its parents are `X` or earlier such commits. A commit `k` before `i` lies on a path
//!   of `P` up to `head` (`P ⊆ ::head`, and a descendant of `k` that is an ancestor of `head`
//!   is not an ancestor of `base`). Indices grow along the path, so it has a first commit
//!   after `i`, whose parent on the path, at index at most `i`, must be at least `i`: `X`. So
//!   `k ∈ ::X`, which gives (A), and `P \ (::X)` is the commits after `i`, whose parents are
//!   in `X::`, which gives (B).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use bytes::Bytes;
use futures::StreamExt as _;
use jj_lib::backend::{ChangeId, CommitId, SecureSig};
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::revset::ResolvedRevsetExpression;
use sea_orm::ConnectionTrait;
use sea_orm::FromQueryResult;
use treat::axum::http::StatusCode;

use super::rows;
use crate::server::enums::ProjectRole;
use crate::server::enums::ProposalState;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::projects::MergeRules;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::jj_repo::jj_err;
use crate::server::repo::job;
use crate::server::repo::snapshot::Snapshot;
use crate::server::server_signing;
use crate::server::signing::{self, CommitSignature, KeyRing};
use crate::server::typeid::ProjectId;

/// Most commits a stack may hold; [`load`] refuses a larger one with `stack_too_large`. Those that
/// landed before ([`landed`]) don't count.
pub const MAX_STACK_COMMITS: usize = 1000;

/// Most commits between the target and the head, with those that landed before: a source bookmark
/// that stays when it merges keeps them forever. [`load`] reads no more of them than their IDs.
const MAX_WALKED_COMMITS: usize = 20_000;

/// One commit of a stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackCommit {
    pub commit_id: CommitId,
    pub change_id: ChangeId,
    /// All parents, in and outside the stack.
    pub parents: Vec<CommitId>,
    /// The commit's tree is a jj conflict.
    pub conflicted: bool,
    /// The commit carries a signature, verified or not.
    pub signed: bool,
    /// The signature and the data it signs, as [`load`] read them; `None` when the commit is
    /// unsigned or was not read through jj.
    pub secure_sig: Option<SecureSig>,
    /// What the signature proves, once [`verify_signatures`] ran.
    pub signature: CommitSignature,
}

impl StackCommit {
    /// Whether the commit counts as signed in a project that accepts the server's signatures
    /// (`server_signed`) or only those of users.
    pub fn is_verified(&self, server_signed: bool) -> bool {
        self.signature.is_accepted(server_signed)
    }
}

/// The commits of `base..head`, parents first, with their choke points.
#[derive(Clone, Debug)]
pub struct Stack {
    base: CommitId,
    head: CommitId,
    commits: Vec<StackCommit>,
    /// The commits of `base..head` that landed before, each with the commit that `base` has for it.
    landed: HashMap<CommitId, CommitId>,
    by_commit: HashMap<CommitId, usize>,
    by_change: HashMap<ChangeId, Vec<usize>>,
    /// `choke_points[i]`: a cut may follow `commits[i]`.
    choke_points: Vec<bool>,
}

/// Why a change cannot be a cut of a stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CutProblem {
    /// No commit of the stack has the change.
    NotInStack,
    /// More than one commit of the stack has the change.
    Divergent,
    /// The change is the stack's head, which ends the tail group.
    Head,
    /// A parallel branch or a merge from outside the stack passes the commit.
    NotChokePoint,
    /// The cut is listed more than once.
    Duplicate,
}

/// A cut that does not apply to a stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutIssue {
    pub change_id: ChangeId,
    pub problem: CutProblem,
}

/// One unmerged merge group: the commits of the stack in `commits`, ending at the cut
/// `boundary`, or at the head for the tail group (`boundary: None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub boundary: Option<ChangeId>,
    /// Indices into [`Stack::commits`].
    pub commits: Range<usize>,
}

/// The groups of a stack in merge order (the tail group last), and the cuts left out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    pub groups: Vec<Group>,
    pub issues: Vec<CutIssue>,
}

impl Stack {
    /// A stack of `commits`, which are `base..head` parents first: every parent inside the
    /// stack comes before its child, and `head` is last (none when `head` is an ancestor of
    /// `base`).
    pub fn new(base: CommitId, head: CommitId, commits: Vec<StackCommit>) -> Self {
        debug_assert!(commits.last().is_none_or(|last| last.commit_id == head));
        let by_commit: HashMap<CommitId, usize> = commits
            .iter()
            .enumerate()
            .map(|(index, commit)| (commit.commit_id.clone(), index))
            .collect();
        let mut by_change: HashMap<ChangeId, Vec<usize>> = HashMap::new();
        for (index, commit) in commits.iter().enumerate() {
            by_change
                .entry(commit.change_id.clone())
                .or_default()
                .push(index);
        }
        // `lowest`: the least parent index of the commits after `j - 1`; `None` once one of
        // them has a parent outside the stack.
        let mut choke_points = vec![false; commits.len()];
        let mut lowest = Some(usize::MAX);
        for j in (1..commits.len()).rev() {
            for parent in &commits[j].parents {
                let index = by_commit.get(parent).copied();
                debug_assert!(
                    index.is_none_or(|index| index < j),
                    "stack commits are not parents first"
                );
                lowest = lowest.zip(index).map(|(lowest, index)| lowest.min(index));
            }
            choke_points[j - 1] = lowest.is_some_and(|lowest| lowest >= j - 1);
        }
        Self {
            base,
            head,
            commits,
            landed: HashMap::new(),
            by_commit,
            by_change,
            choke_points,
        }
    }

    /// This stack, whose commits are [`unlanded`] by `landed`.
    pub fn with_landed(mut self, landed: HashMap<CommitId, CommitId>) -> Self {
        self.landed = landed;
        self
    }

    /// The commits between the base and the head that landed before, which the stack leaves out,
    /// each with the commit that the base has for it.
    pub fn landed(&self) -> &HashMap<CommitId, CommitId> {
        &self.landed
    }

    /// Whether landing the whole stack with the `rebase` strategy keeps every commit: each one has a
    /// parent in the stack or sits on its base, and none on a commit that landed as another one. If
    /// not, a merge rewrites commits of the first group already, with either strategy.
    pub fn keeps_commits(&self) -> bool {
        self.is_landed()
            || self.commits.iter().all(|commit| {
                let mut parents = commit.parents.iter();
                parents
                    .clone()
                    .any(|parent| *parent == self.base || self.by_commit.contains_key(parent))
                    && !parents.any(|parent| self.landed.contains_key(parent))
            })
    }

    /// Whether every commit landed before. The stack then still holds the head, for a merge to
    /// record that.
    pub fn is_landed(&self) -> bool {
        self.landed.contains_key(&self.head)
    }

    /// Where a diff of what the stack changes starts, as the end of a range: at the base, or, when
    /// the stack only builds on one commit that landed before, there.
    pub fn start(&self) -> &CommitId {
        let mut outside = (self.commits.iter())
            .flat_map(|commit| &commit.parents)
            .filter(|parent| !self.by_commit.contains_key(*parent));
        match outside.next() {
            Some(first)
                if self.landed.contains_key(first) && outside.all(|parent| parent == first) =>
            {
                first
            }
            _ => &self.base,
        }
    }

    /// [`verify_signatures`] of every commit.
    pub async fn verify_signatures<C: ConnectionTrait>(
        &mut self,
        db: &C,
        keys: &KeyRing,
        project_id: &ProjectId,
    ) -> ApiResult<()> {
        verify_signatures(db, keys, project_id, &mut self.commits).await
    }

    pub fn base(&self) -> &CommitId {
        &self.base
    }

    pub fn head(&self) -> &CommitId {
        &self.head
    }

    /// The commits, parents first.
    pub fn commits(&self) -> &[StackCommit] {
        &self.commits
    }

    pub fn len(&self) -> usize {
        self.commits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
    }

    /// The index of a commit in [`Stack::commits`].
    pub fn index_of(&self, commit: &CommitId) -> Option<usize> {
        self.by_commit.get(commit).copied()
    }

    /// The commit of `change` in this stack; the newest one of a divergent change.
    pub fn commit_of(&self, change: &ChangeId) -> Option<&CommitId> {
        let index = *self.by_change.get(change)?.last()?;
        Some(&self.commits[index].commit_id)
    }

    /// The commits of a group of this stack.
    pub fn group_commits(&self, group: &Group) -> &[StackCommit] {
        &self.commits[group.commits.clone()]
    }

    pub fn commit_ids(&self) -> Vec<CommitId> {
        (self.commits.iter())
            .map(|commit| commit.commit_id.clone())
            .collect()
    }

    /// The change IDs of a group in reverse hex.
    pub fn change_ids(&self, group: &Group) -> Vec<String> {
        (self.group_commits(group).iter())
            .map(|commit| commit.change_id.reverse_hex())
            .collect()
    }

    /// The last commit of a group, which checks and merges target; `None` for an empty group.
    pub fn tip(&self, group: &Group) -> Option<&StackCommit> {
        self.group_commits(group).last()
    }

    /// The indices that may take a cut, in order.
    pub fn choke_points(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.commits.len()).filter(|&index| self.choke_points[index])
    }

    /// The index of the commit a cut at `change_id` follows, if it is a valid cut.
    pub fn cut_index(&self, change_id: &ChangeId) -> Result<usize, CutProblem> {
        match self.by_change.get(change_id).map(Vec::as_slice) {
            None | Some([]) => Err(CutProblem::NotInStack),
            Some(&[index]) if index + 1 == self.commits.len() => Err(CutProblem::Head),
            Some(&[index]) if self.choke_points[index] => Ok(index),
            Some([_]) => Err(CutProblem::NotChokePoint),
            Some(_) => Err(CutProblem::Divergent),
        }
    }

    /// The groups the `cuts` (boundary change IDs, in any order) make, in topological order,
    /// with the tail group up to the head last. Cuts that are not valid here are reported in
    /// [`Partition::issues`], in input order, and left out.
    pub fn partition(&self, cuts: &[ChangeId]) -> Partition {
        let mut seen = HashSet::new();
        let mut valid = Vec::new();
        let mut issues = Vec::new();
        for cut in cuts {
            let found = if seen.insert(cut) {
                self.cut_index(cut)
            } else {
                Err(CutProblem::Duplicate)
            };
            match found {
                Ok(index) => valid.push((index, cut)),
                Err(problem) => issues.push(CutIssue {
                    change_id: cut.clone(),
                    problem,
                }),
            }
        }
        valid.sort_unstable_by_key(|&(index, _)| index);
        let mut groups = Vec::with_capacity(valid.len() + 1);
        let mut start = 0;
        for (index, cut) in valid {
            groups.push(Group {
                boundary: Some(cut.clone()),
                commits: start..index + 1,
            });
            start = index + 1;
        }
        groups.push(Group {
            boundary: None,
            commits: start..self.commits.len(),
        });
        Partition { groups, issues }
    }

    /// The changes of the groups of `partition` that `drafts` names by their boundary (`None`: the
    /// tail group). Of a cut that doesn't apply to the stack, only the change itself is known.
    pub fn draft_changes(
        &self,
        partition: &Partition,
        drafts: &HashSet<Option<ChangeId>>,
    ) -> HashSet<ChangeId> {
        let groups = partition.groups.iter();
        groups
            .filter(|group| drafts.contains(&group.boundary))
            .flat_map(|group| self.group_commits(group))
            .map(|commit| &commit.change_id)
            .chain(drafts.iter().flatten())
            .cloned()
            .collect()
    }

    /// Whether `group` has one of `changes`.
    pub fn holds(&self, group: &Group, changes: &HashSet<ChangeId>) -> bool {
        let mut commits = self.group_commits(group).iter();
        commits.any(|commit| changes.contains(&commit.change_id))
    }

    /// The changes with a commit below one of `changes` that `after` no longer has, whose own commit
    /// it has no longer either: `after` may hold there what the missing change had.
    pub fn rewritten_below(&self, after: &Stack, changes: &HashSet<ChangeId>) -> Vec<ChangeId> {
        let mut below: HashSet<&CommitId> = HashSet::new();
        let mut rewritten = Vec::new();
        for commit in self.commits.iter().rev() {
            let is_below = below.contains(&commit.commit_id);
            if is_below && !after.by_commit.contains_key(&commit.commit_id) {
                rewritten.push(commit.change_id.clone());
            }
            let gone = changes.contains(&commit.change_id)
                && !after.by_change.contains_key(&commit.change_id);
            if is_below || gone {
                below.extend(&commit.parents);
            }
        }
        rewritten
    }

    /// The index of the one commit of `change_id`; `None` when absent or divergent.
    fn single_index(&self, change_id: &ChangeId) -> Option<usize> {
        match self.by_change.get(change_id).map(Vec::as_slice) {
            Some(&[index]) => Some(index),
            _ => None,
        }
    }
}

/// Verifies the signatures of `commits` of the project `project_id` with `keys` and the records of
/// the server's own ([`server_signing::settle`]), setting each [`StackCommit::signature`].
pub async fn verify_signatures<C: ConnectionTrait>(
    db: &C,
    keys: &KeyRing,
    project_id: &ProjectId,
    commits: &mut [StackCommit],
) -> ApiResult<()> {
    let made = commits.iter().map(|commit| commit.secure_sig.as_ref());
    let made = signing::verify_commits(keys, made).await?;
    for (commit, signature) in commits.iter_mut().zip(made) {
        commit.signature = signature;
    }
    let signatures = commits
        .iter_mut()
        .map(|commit| (commit.commit_id.hex(), &mut commit.signature));
    server_signing::settle(db, keys, project_id, signatures).await?;
    Ok(())
}

/// A stack over [`MAX_STACK_COMMITS`] commits.
pub fn stack_too_large() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "stack_too_large",
        format!("the stack has more than {MAX_STACK_COMMITS} commits"),
    )
}

/// Refuses to look at more than [`MAX_WALKED_COMMITS`] commits.
pub(super) fn check_walk(commits: usize) -> ApiResult<()> {
    if commits <= MAX_WALKED_COMMITS {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "stack_too_large",
        format!(
            "the source has more than {MAX_WALKED_COMMITS} commits that the target doesn't have, \
             including those that landed as other commits"
        ),
    ))
}

/// How many records [`landed`] follows from one commit to the next: a merge of a part of a proposal
/// rewrites the rest, which adds one each time. What takes more counts as not landed.
const MAX_REWRITES: usize = 100;

/// The commits among `ids`, which are `base..head` parents first, that merges of proposals landed
/// under other commit IDs, each with that commit, which `base` has. It has a commit only together
/// with all its ancestors among `ids`.
///
/// The records are of exact commits, so an amended change is another commit, and one whose merge
/// was undone on the target counts again.
pub(super) async fn landed(
    project: &Project,
    base: &CommitId,
    ids: &[CommitId],
) -> ApiResult<HashMap<CommitId, CommitId>> {
    let mut found = HashMap::new();
    // From each rewritten commit to those that replaced it.
    let mut records: Vec<(CommitId, CommitId)> = Vec::new();
    let mut seen: HashSet<CommitId> = ids.iter().cloned().collect();
    let mut wanted: Vec<String> = ids.iter().map(CommitId::hex).collect();
    for _ in 0..MAX_REWRITES {
        if wanted.is_empty() {
            break;
        }
        let rows = project.storage.landed_commits(project.id, &wanted).await?;
        wanted.clear();
        for (old, new) in rows {
            let ids = CommitId::try_from_hex(&old).zip(CommitId::try_from_hex(&new));
            let Some((old, new)) = ids else { continue };
            if seen.insert(new.clone()) {
                wanted.push(new.hex());
            }
            records.push((old, new));
        }
    }
    if records.is_empty() {
        return Ok(found);
    }
    project.with_graph(|graph| {
        let Some(base) = graph.lookup(base.as_bytes()) else {
            return;
        };
        let nodes: Vec<_> = (records.iter())
            .filter_map(|(_, new)| graph.lookup(new.as_bytes()))
            .collect();
        let outside: HashSet<_> = graph.missing(&nodes, &[base]).into_iter().collect();
        // Back from what the target has to all that it was before, each once.
        let mut before: HashMap<&CommitId, Vec<&CommitId>> = HashMap::new();
        let mut todo = Vec::new();
        for (old, new) in &records {
            before.entry(new).or_default().push(old);
            if (graph.lookup(new.as_bytes())).is_some_and(|node| !outside.contains(&node)) {
                todo.push((new, new));
            }
        }
        let mut valid: HashMap<CommitId, CommitId> = HashMap::new();
        while let Some((commit, on_target)) = todo.pop() {
            for old in before.remove(commit).unwrap_or_default() {
                if !valid.contains_key(old) {
                    valid.insert(old.clone(), on_target.clone());
                    todo.push((old, on_target));
                }
            }
        }
        let inside: HashSet<&[u8]> = ids.iter().map(CommitId::as_bytes).collect();
        let mut left_out: HashSet<&[u8]> = HashSet::new();
        for id in ids {
            let Some(new) = valid.remove(id) else {
                continue;
            };
            let alone = graph.commit(id.as_bytes()).is_some_and(|commit| {
                (commit.parents.iter())
                    .all(|parent| !inside.contains(&**parent) || left_out.contains(&**parent))
            });
            if alone {
                left_out.insert(id.as_bytes());
                found.insert(id.clone(), new);
            }
        }
    });
    Ok(found)
}

/// The commits of a stack: `ids`, which are `base..head` parents first, without those that `landed`
/// before, or the head alone if all did. More than [`MAX_STACK_COMMITS`] are `stack_too_large`.
pub(super) fn unlanded(
    mut ids: Vec<CommitId>,
    landed: &HashMap<CommitId, CommitId>,
) -> ApiResult<Vec<CommitId>> {
    if !landed.is_empty() {
        let head = ids.last().cloned();
        ids.retain(|id| !landed.contains_key(id));
        if ids.is_empty() {
            ids.extend(head);
        }
    }
    if ids.len() > MAX_STACK_COMMITS {
        return Err(stack_too_large());
    }
    Ok(ids)
}

/// The commits among `ids`, in any order, that the target at `base` has, as they are or under other
/// commit IDs ([`landed`]).
pub(super) async fn on_target(
    project: &Project,
    base: &CommitId,
    mut ids: Vec<CommitId>,
) -> ApiResult<HashSet<CommitId>> {
    let mut found: HashSet<CommitId> = project.with_graph(|graph| {
        // A commit is added to the graph after its parents.
        ids.sort_by_key(|id| graph.lookup(id.as_bytes()));
        let inside = graph.ancestors(graph.lookup(base.as_bytes()));
        ids.iter()
            .filter(|id| {
                let node = graph.lookup(id.as_bytes());
                node.is_some_and(|node| inside[node as usize])
            })
            .cloned()
            .collect()
    });
    ids.retain(|id| !found.contains(id));
    found.extend(landed(project, base, &ids).await?.into_keys());
    Ok(found)
}

/// Whether [`load`] failed because the stack cannot be read: a pruned commit, or too many.
pub fn unreadable(err: &ApiError) -> bool {
    matches!(err.code, "object_not_found" | "stack_too_large")
}

/// Reads the stack `base..head` of `snapshot`, hidden commits included, as a job under
/// [`Limits::revset_timeout`](crate::server::project::Limits::revset_timeout). An unknown
/// `base` or `head` is `object_not_found`; more than [`MAX_STACK_COMMITS`] commits is
/// `stack_too_large`. Commits that [`landed`] before are left out.
pub async fn load(snapshot: &Snapshot, base: &CommitId, head: &CommitId) -> ApiResult<Stack> {
    let ids = walk(snapshot, base, head).await?;
    let landed = landed(snapshot.project(), base, &ids).await?;
    let ids = unlanded(ids, &landed)?;
    read(snapshot, base, head, ids, landed).await
}

/// The stack of a proposal whose `head` the target at `base` has as it is, such as after a
/// fast-forward of another proposal with the same commits: the head alone, landed as itself, as
/// [`load`] gives a stack that landed under other commit IDs.
pub(super) async fn load_landed(
    snapshot: &Snapshot,
    base: &CommitId,
    head: &CommitId,
) -> ApiResult<Stack> {
    let landed = HashMap::from([(head.clone(), head.clone())]);
    read(snapshot, base, head, vec![head.clone()], landed).await
}

/// The stack of the commits `ids`, as a job.
async fn read(
    snapshot: &Snapshot,
    base: &CommitId,
    head: &CommitId,
    ids: Vec<CommitId>,
    landed: HashMap<CommitId, CommitId>,
) -> ApiResult<Stack> {
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let (base, head) = (base.clone(), head.clone());
    let timeout = project.limits().revset_timeout;
    job::run(&project.clone(), Some(timeout), move || {
        futures::executor::block_on(async {
            let raw: Vec<Bytes> = ids.iter().map(rows::id_bytes).collect();
            job::prefetch_signatures(&project, &raw).await?;
            let mut commits = Vec::with_capacity(ids.len());
            for id in ids {
                job::check()?;
                let commit = repo
                    .store()
                    .get_commit_async(&id)
                    .await
                    .map_err(backend_err)?;
                commits.push(StackCommit {
                    change_id: commit.change_id().clone(),
                    parents: commit.parent_ids().to_vec(),
                    conflicted: commit.has_conflict(),
                    signed: commit.is_signed(),
                    secure_sig: commit.store_commit().secure_sig.clone(),
                    signature: CommitSignature::Unverified,
                    commit_id: id,
                });
            }
            Ok(Stack::new(base, head, commits).with_landed(landed))
        })
    })
    .await
}

/// The commits `base..head`, parents first, as a job.
async fn walk(snapshot: &Snapshot, base: &CommitId, head: &CommitId) -> ApiResult<Vec<CommitId>> {
    let project = snapshot.project();
    let repo = snapshot.repo().clone();
    let (base, head) = (base.clone(), head.clone());
    let timeout = project.limits().revset_timeout;
    job::run(project, Some(timeout), move || {
        let jj = repo.as_ref();
        for id in [&base, &head] {
            if !jj.index().has_id(id).map_err(jj_err)? {
                return Err(ApiError::not_found(
                    "object_not_found",
                    format!("commit {} not found", id.hex()),
                ));
            }
        }
        let range = ResolvedRevsetExpression::commits(vec![base.clone()])
            .range(&ResolvedRevsetExpression::commits(vec![head.clone()]));
        let evaluated = range.evaluate(jj)?;
        futures::executor::block_on(async {
            // jj's order is children first.
            let mut ids = Vec::new();
            let mut stream = evaluated.stream();
            while let Some(id) = stream.next().await {
                job::check()?;
                ids.push(id?);
                check_walk(ids.len())?;
            }
            ids.reverse();
            Ok(ids)
        })
    })
    .await
}

/// What [`reconcile`] did with a cut that broke: moved it to `new`, or dropped it (`None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CutDecision {
    pub old: ChangeId,
    pub new: Option<ChangeId>,
}

/// Fits the `cuts` of `previous` to `current` (Section 4, step 4). A cut that is still valid
/// stays. A broken one (abandoned, squashed, now inside a fork, now the head, or divergent)
/// walks its ancestors in `previous`, nearest first, to the first whose change is a valid cut
/// of `current`, and moves there, unless another cut holds that place, which drops it, as does
/// finding none. Broken cuts are handled from the oldest, so a lower cut keeps its place over
/// a higher one snapping onto it. Repeated cuts count once. Gives what happened to the broken cuts,
/// in the order they were handled.
pub fn reconcile(previous: &Stack, current: &Stack, cuts: &[ChangeId]) -> Vec<CutDecision> {
    let mut seen = HashSet::new();
    let mut held: HashSet<usize> = HashSet::new();
    let mut broken = Vec::new();
    for cut in cuts {
        if !seen.insert(cut) {
            continue;
        }
        match current.cut_index(cut) {
            Ok(index) => {
                held.insert(index);
            }
            Err(_) => broken.push((previous.single_index(cut), cut)),
        }
    }
    // Cuts unknown to `previous` (`None`) drop first.
    broken.sort_by_key(|&(index, _)| index);
    let mut decisions = Vec::with_capacity(broken.len());
    for (start, cut) in broken {
        let new = start
            .and_then(|start| snap(previous, current, start))
            .filter(|(index, _)| held.insert(*index))
            .map(|(_, change)| change);
        decisions.push(CutDecision {
            old: cut.clone(),
            new,
        });
    }
    decisions
}

/// The nearest proper ancestor of `previous.commits[start]` in `previous` whose change is a
/// valid cut of `current`, with its index in `current`. Walking indices downwards visits a
/// commit after all its descendants in the stack.
fn snap(previous: &Stack, current: &Stack, start: usize) -> Option<(usize, ChangeId)> {
    let mut reached = vec![false; start + 1];
    reached[start] = true;
    for index in (0..=start).rev() {
        if !reached[index] {
            continue;
        }
        let commit = &previous.commits[index];
        if index != start
            && let Ok(found) = current.cut_index(&commit.change_id)
        {
            return Some((found, commit.change_id.clone()));
        }
        for parent in &commit.parents {
            if let Some(&parent) = previous.by_commit.get(parent) {
                reached[parent] = true;
            }
        }
    }
    None
}

/// For each group, the users who approve it, sorted (Section 4, step 5): `U` approves a group
/// iff `approved` has each of its commits, which are those that `U`'s latest verdict on their change
/// approves. An empty group has no approvers. Whether an approver counts (the author does not) is
/// the caller's to decide.
pub fn approvals<U: Ord + Clone>(
    stack: &Stack,
    groups: &[Group],
    approved: &BTreeMap<U, HashSet<CommitId>>,
) -> Vec<Vec<U>> {
    let approvers = |group| {
        let commits = stack.group_commits(group);
        let mut users = Vec::new();
        for (user, approved) in approved.iter().filter(|_| !commits.is_empty()) {
            if commits
                .iter()
                .all(|commit| approved.contains(&commit.commit_id))
            {
                users.push(user.clone());
            }
        }
        users
    };
    groups.iter().map(approvers).collect()
}

/// What the database knows of a group, for [`gates`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GroupStatus {
    pub draft: bool,
    /// Approvers that count toward the gate: maintainers of the project, the author excluded.
    pub approvals: usize,
    /// Every approver from [`approvals`], the author excluded, whether or not they count.
    pub total_approvals: usize,
}

/// The role a merge needs, and whether the caller has it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleGate {
    pub required: ProjectRole,
    pub satisfied: bool,
}

/// The approvals of a group: only approvals by maintainers of the project count toward
/// `required`; `total` also has the others, which are shown but do not count.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalGate {
    /// Approvals that count: by maintainers, the author excluded.
    pub count: i64,
    /// Every approval, the author excluded.
    pub total: i64,
    pub required: i64,
    pub satisfied: bool,
}

/// The state of a group's checks.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChecksStatus {
    /// The project does not require checks.
    NotRequired,
    /// The project requires checks, but this server runs no CI; this does not block (D2).
    NotConfigured,
    /// A run of this exact candidate passed.
    Passed,
    /// A run of this exact candidate failed, timed out, or could not run.
    Failed,
    /// A run of this candidate is queued or running.
    Pending,
    /// No run covers this candidate: none ran, or the one that did was built on another base.
    Missing,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChecksGate {
    pub status: ChecksStatus,
    /// The project requires checks and this server can run them.
    pub required: bool,
    /// The gate lets the group through.
    pub satisfied: bool,
}

impl ChecksGate {
    /// Checks are not a gate of the project.
    pub fn not_required() -> Self {
        Self {
            status: ChecksStatus::NotRequired,
            required: false,
            satisfied: true,
        }
    }

    /// Checks are required, but a server without CI cannot enforce them (D2).
    pub fn not_configured() -> Self {
        Self {
            status: ChecksStatus::NotConfigured,
            required: false,
            satisfied: true,
        }
    }

    /// A gate on an exact candidate whose run is `status`.
    pub fn of(status: ChecksStatus) -> Self {
        Self {
            status,
            required: status.required(),
            satisfied: status.satisfied(),
        }
    }
}

impl ChecksStatus {
    /// Checks are a gate the server can enforce.
    pub fn required(self) -> bool {
        !matches!(self, Self::NotRequired | Self::NotConfigured)
    }

    /// The status lets the group through.
    pub fn satisfied(self) -> bool {
        !matches!(self, Self::Failed | Self::Pending | Self::Missing)
    }
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictGate {
    /// The project forbids merging conflicts.
    pub enforced: bool,
    /// Reverse-hex change IDs of the group's conflicted commits.
    pub conflicted_change_ids: Vec<String>,
    pub satisfied: bool,
}

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureGate {
    /// The project requires signed changes.
    pub required: bool,
    /// Reverse-hex change IDs of the group's commits without a signature that counts here:
    /// unsigned, or signed by a key no active user registered, or not validly, or by this server
    /// without counting ([`server_signing::settle`]) or when the project accepts only users' keys.
    pub unverified_change_ids: Vec<String>,
    /// The project takes only users' keys, and a merge would rewrite the changes, as they don't sit
    /// on the target. Someone has to rebase and sign them first.
    pub needs_rebase: bool,
    pub satisfied: bool,
}

/// A proposal that has not merged yet, though another one depends on it.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct UnmergedDependency {
    /// The path of its project.
    pub path: String,
    pub number: i64,
    pub title: String,
    /// `draft`, `open`, or `closed`.
    pub state: ProposalState,
    /// How many of its merge groups landed already.
    pub merged_groups: i64,
}

/// The proposals this one depends on ([`super::links`]). Each must have merged as a whole.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DependencyGate {
    /// The dependencies that block the merge and that the viewer may read, by project and number.
    pub unmerged: Vec<UnmergedDependency>,
    /// How many more block it, in projects that the viewer may not read.
    pub hidden: i64,
    pub satisfied: bool,
}

impl DependencyGate {
    pub fn of(unmerged: Vec<UnmergedDependency>, hidden: i64) -> Self {
        Self {
            satisfied: unmerged.is_empty() && hidden == 0,
            unmerged,
            hidden,
        }
    }
}

/// The gate of a proposal without an unmerged dependency.
impl Default for DependencyGate {
    fn default() -> Self {
        Self::of(Vec::new(), 0)
    }
}

/// Whether the server can rebase the stack.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComplexityGate {
    /// The changes of the stack that merge more than the server does
    /// ([`merges`](crate::server::repo::merges)), when a merge has to rebase them.
    pub complex_change_ids: Vec<String>,
    /// There are none. A rebase can still turn out too complex on the way, which only its merge or
    /// preview tells.
    pub satisfied: bool,
}

impl Default for ComplexityGate {
    fn default() -> Self {
        Self {
            complex_change_ids: Vec::new(),
            satisfied: true,
        }
    }
}

/// The merge gates of one unmerged group.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeGates {
    pub role: RoleGate,
    pub approvals: ApprovalGate,
    pub checks: ChecksGate,
    pub conflicts: ConflictGate,
    pub signatures: SignatureGate,
    /// The same for every group: a dependency blocks the whole proposal.
    pub dependencies: DependencyGate,
    /// The same for every group: a merge rebases the groups after it too.
    pub complexity: ComplexityGate,
    /// The group is the first unmerged one.
    pub is_next: bool,
    pub draft: bool,
    /// An earlier group is a draft.
    pub draft_above: bool,
    /// An earlier group fails its approval, checks, conflict, or signature gate; merging this
    /// group merges the earlier ones too.
    pub blocked_above: bool,
    /// Every gate passes for the caller, and the group has commits.
    pub mergeable: bool,
}

/// The merge gates of each group of `stack` (Section 4, step 6), for a caller with the role
/// `caller` ([`projects::role_of`](crate::server::projects::role_of)). `statuses` lines up with `groups`, which are in merge order;
/// `checks` does too, holding each group's checks gate when the project's checks run here (empty
/// otherwise). `dependencies` and `complexity` hold for every group.
pub fn gates(
    stack: &Stack,
    groups: &[Group],
    statuses: &[GroupStatus],
    settings: &MergeRules,
    caller: Option<ProjectRole>,
    checks: &[ChecksGate],
    dependencies: &DependencyGate,
    complexity: &ComplexityGate,
) -> Vec<MergeGates> {
    debug_assert_eq!(groups.len(), statuses.len());
    let role = RoleGate {
        required: settings.role,
        satisfied: caller >= Some(settings.role),
    };
    let fallback = if settings.checks_pass {
        ChecksGate::not_configured()
    } else {
        ChecksGate::not_required()
    };
    let needs_rebase = !settings.web_commits() && !stack.keeps_commits();
    let mut draft_above = false;
    let mut blocked_above = false;
    let mut reports = Vec::with_capacity(groups.len());
    for (index, (group, status)) in groups.iter().zip(statuses).enumerate() {
        let checks = checks.get(index).copied().unwrap_or(fallback);
        let commits = stack.group_commits(group);
        let changes = |keep: &dyn Fn(&StackCommit) -> bool| -> Vec<String> {
            commits
                .iter()
                .filter(|commit| keep(commit))
                .map(|commit| commit.change_id.reverse_hex())
                .collect()
        };
        let approvals = ApprovalGate {
            count: saturating_i64(status.approvals),
            total: saturating_i64(status.total_approvals),
            required: i64::from(settings.approvals_required),
            satisfied: status.approvals
                >= usize::try_from(settings.approvals_required).unwrap_or(0),
        };
        let conflicted_change_ids = changes(&|commit| commit.conflicted);
        let conflicts = ConflictGate {
            enforced: settings.no_conflicts,
            satisfied: !settings.no_conflicts || conflicted_change_ids.is_empty(),
            conflicted_change_ids,
        };
        let unverified_change_ids = changes(&|commit| !commit.is_verified(settings.server_signed));
        let signatures = SignatureGate {
            required: settings.changes_signed,
            satisfied: !settings.changes_signed
                || (unverified_change_ids.is_empty() && !needs_rebase),
            unverified_change_ids,
            needs_rebase,
        };
        let ready =
            approvals.satisfied && checks.satisfied && conflicts.satisfied && signatures.satisfied;
        reports.push(MergeGates {
            mergeable: role.satisfied
                && dependencies.satisfied
                && complexity.satisfied
                && ready
                && !status.draft
                && !draft_above
                && !blocked_above
                && !commits.is_empty(),
            role: role.clone(),
            approvals,
            checks,
            conflicts,
            signatures,
            dependencies: dependencies.clone(),
            complexity: complexity.clone(),
            is_next: index == 0,
            draft: status.draft,
            draft_above,
            blocked_above,
        });
        draft_above |= status.draft;
        blocked_above |= !ready;
    }
    reports
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::signing::Signer;
    use crate::server::typeid::{SigningKeyId, UserId};

    /// Change IDs `[n; 16]`, commit IDs `[n; 20]`.
    fn change(n: u8) -> ChangeId {
        ChangeId::new(vec![n; 16])
    }

    fn commit(n: u8) -> CommitId {
        CommitId::new(vec![n; 20])
    }

    fn signed_by_alice() -> CommitSignature {
        CommitSignature::Verified(Signer {
            key_id: SigningKeyId::new(),
            fingerprint: "SHA256:alice".to_owned(),
            user_id: UserId::new(),
            username: "alice".to_owned(),
        })
    }

    /// A stack on the trunk commit 0 of `(commit, change, parents)`, parents first; the last
    /// commit is the head.
    fn stack_of(commits: &[(u8, u8, &[u8])]) -> Stack {
        let commits: Vec<StackCommit> = commits
            .iter()
            .map(|&(id, change_seed, parents)| StackCommit {
                commit_id: commit(id),
                change_id: change(change_seed),
                parents: parents.iter().map(|&parent| commit(parent)).collect(),
                conflicted: false,
                signed: true,
                secure_sig: None,
                signature: signed_by_alice(),
            })
            .collect();
        let head = commits
            .last()
            .map_or(commit(0), |last| last.commit_id.clone());
        Stack::new(commit(0), head, commits)
    }

    /// A stack whose commit `n` has the change `n`.
    fn simple(commits: &[(u8, &[u8])]) -> Stack {
        let commits: Vec<(u8, u8, &[u8])> = commits
            .iter()
            .map(|&(id, parents)| (id, id, parents))
            .collect();
        stack_of(&commits)
    }

    fn choke_points(stack: &Stack) -> Vec<usize> {
        stack.choke_points().collect()
    }

    fn ranges(partition: &Partition) -> Vec<(Option<ChangeId>, Range<usize>)> {
        partition
            .groups
            .iter()
            .map(|group| (group.boundary.clone(), group.commits.clone()))
            .collect()
    }

    fn linear() -> Stack {
        simple(&[(1, &[0]), (2, &[1]), (3, &[2]), (4, &[3])])
    }

    #[test]
    fn every_commit_of_a_linear_stack_but_the_head_is_a_choke_point() {
        let stack = linear();
        assert_eq!(choke_points(&stack), [0, 1, 2]);
        assert_eq!(stack.cut_index(&change(4)), Err(CutProblem::Head));

        let partition = stack.partition(&[change(3), change(1)]);
        assert!(partition.issues.is_empty());
        assert_eq!(
            ranges(&partition),
            [
                (Some(change(1)), 0..1),
                (Some(change(3)), 1..3),
                (None, 3..4),
            ]
        );
        let tail = &partition.groups[2];
        assert_eq!(stack.tip(tail).unwrap().commit_id, commit(4));

        let whole = stack.partition(&[]);
        assert_eq!(ranges(&whole), [(None, 0..4)]);
    }

    #[test]
    fn a_diamond_is_one_unit_with_cuts_around_it() {
        // 1 → (2 | 3) → 4 → 5
        let stack = simple(&[(1, &[0]), (2, &[1]), (3, &[1]), (4, &[2, 3]), (5, &[4])]);
        assert_eq!(choke_points(&stack), [0, 3]);
        assert_eq!(stack.cut_index(&change(2)), Err(CutProblem::NotChokePoint));
        assert_eq!(stack.cut_index(&change(3)), Err(CutProblem::NotChokePoint));

        let partition = stack.partition(&[change(4), change(1), change(2)]);
        assert_eq!(
            partition.issues,
            [CutIssue {
                change_id: change(2),
                problem: CutProblem::NotChokePoint,
            }]
        );
        assert_eq!(
            ranges(&partition),
            [
                (Some(change(1)), 0..1),
                (Some(change(4)), 1..4),
                (None, 4..5),
            ]
        );
    }

    #[test]
    fn a_merge_from_trunk_invalidates_the_cuts_before_it() {
        // 9 is a trunk commit outside the stack.
        let stack = simple(&[(1, &[0]), (2, &[1]), (3, &[2, 9]), (4, &[3])]);
        assert_eq!(choke_points(&stack), [2]);
        assert_eq!(stack.cut_index(&change(1)), Err(CutProblem::NotChokePoint));
        assert_eq!(stack.cut_index(&change(2)), Err(CutProblem::NotChokePoint));
        assert_eq!(stack.cut_index(&change(3)), Ok(2));
    }

    #[test]
    fn a_parallel_root_invalidates_the_cuts_beside_it() {
        // Two roots on trunk merged at 3.
        let stack = simple(&[(1, &[0]), (2, &[0]), (3, &[1, 2]), (4, &[3])]);
        assert_eq!(choke_points(&stack), [2]);
    }

    #[test]
    fn cuts_outside_the_stack_divergent_or_repeated_are_reported() {
        // Commits 2 and 3 share change 2.
        let stack = stack_of(&[(1, 1, &[0]), (2, 2, &[1]), (3, 2, &[2]), (4, 4, &[3])]);
        let partition = stack.partition(&[change(1), change(8), change(2), change(4), change(1)]);
        let problems: Vec<_> = partition
            .issues
            .iter()
            .map(|issue| (issue.change_id.clone(), issue.problem))
            .collect();
        assert_eq!(
            problems,
            [
                (change(8), CutProblem::NotInStack),
                (change(2), CutProblem::Divergent),
                (change(4), CutProblem::Head),
                (change(1), CutProblem::Duplicate),
            ]
        );
        assert_eq!(ranges(&partition), [(Some(change(1)), 0..1), (None, 1..4)]);
    }

    #[test]
    fn an_empty_stack_has_one_empty_group() {
        let stack = simple(&[]);
        assert!(stack.is_empty());
        let partition = stack.partition(&[change(1)]);
        assert_eq!(ranges(&partition), [(None, 0..0)]);
        assert_eq!(partition.issues[0].problem, CutProblem::NotInStack);
    }

    #[test]
    fn an_abandoned_boundary_snaps_to_its_parent() {
        let previous = linear();
        // Change 3 abandoned; 4 rebased onto 2 as commit 14.
        let current = stack_of(&[(1, 1, &[0]), (2, 2, &[1]), (14, 4, &[2])]);
        let result = reconcile(&previous, &current, &[change(1), change(3)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(3),
                new: Some(change(2)),
            }]
        );
    }

    #[test]
    fn a_squashed_boundary_snaps_to_the_change_it_was_squashed_into() {
        let previous = linear();
        // Change 2 squashed into 1 (commit 11); 3 and 4 rebased.
        let current = stack_of(&[(11, 1, &[0]), (13, 3, &[11]), (14, 4, &[13])]);
        let result = reconcile(&previous, &current, &[change(2)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(2),
                new: Some(change(1)),
            }]
        );
    }

    #[test]
    fn a_boundary_without_surviving_ancestors_or_onto_a_held_cut_is_dropped() {
        let previous = linear();
        // Changes 1 and 2 abandoned.
        let current = stack_of(&[(13, 3, &[0]), (14, 4, &[13])]);
        let result = reconcile(&previous, &current, &[change(2), change(3)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(2),
                new: None,
            }]
        );

        // Change 3 abandoned; its cut would land on the cut at 2.
        let current = stack_of(&[(1, 1, &[0]), (2, 2, &[1]), (14, 4, &[2])]);
        let result = reconcile(&previous, &current, &[change(3), change(2)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(3),
                new: None,
            }]
        );

        // Not in the previous stack and not valid now.
        let result = reconcile(&previous, &current, &[change(9)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(9),
                new: None,
            }]
        );
    }

    #[test]
    fn a_boundary_moved_into_a_fork_snaps_above_it() {
        let previous = linear();
        // 2 now has a sibling 5; 3 merges both.
        let current = simple(&[(1, &[0]), (2, &[1]), (5, &[1]), (3, &[2, 5]), (4, &[3])]);
        let result = reconcile(&previous, &current, &[change(2), change(3)]);
        assert_eq!(
            result,
            [CutDecision {
                old: change(2),
                new: Some(change(1)),
            }]
        );
    }

    #[test]
    fn a_boundary_that_became_the_head_snaps_below_it() {
        let previous = linear();
        let current = simple(&[(1, &[0]), (2, &[1]), (3, &[2])]);
        let result = reconcile(&previous, &current, &[change(3)]);
        assert_eq!(result[0].new, Some(change(2)));
    }

    #[test]
    fn approvals_need_every_commit_of_a_group() {
        let stack = simple(&[(1, &[0]), (2, &[1]), (3, &[2])]);
        let approved: BTreeMap<_, HashSet<CommitId>> = [
            ("alice", &[1, 2, 3][..]),
            ("bob", &[1]),
            ("carol", &[1, 2]),
            // An older version of change 2.
            ("dave", &[1, 7, 3]),
        ]
        .into_iter()
        .map(|(user, commits)| (user, commits.iter().map(|&n| commit(n)).collect()))
        .collect();
        let approvers =
            |cuts: &[ChangeId]| approvals(&stack, &stack.partition(cuts).groups, &approved);
        assert_eq!(
            approvers(&[change(1)]),
            [vec!["alice", "bob", "carol", "dave"], vec!["alice"]]
        );
        // Moving the cut down shrinks the second group: carol's approval of 1 and 2 holds.
        assert_eq!(
            approvers(&[change(2)]),
            [vec!["alice", "carol"], vec!["alice", "dave"]]
        );
        assert_eq!(approvers(&[]), [vec!["alice"]]);
        // Both commits of a divergent change count.
        let divergent = stack_of(&[(1, 1, &[0]), (2, 1, &[1]), (3, 3, &[2])]);
        let groups = divergent.partition(&[]).groups;
        assert_eq!(approvals(&divergent, &groups, &approved), [vec!["alice"]]);
    }

    #[test]
    fn draft_changes_stay_draft_wherever_the_cuts_go() {
        let stack = linear();
        let drafts = |cuts: &[ChangeId], drafts: &[Option<ChangeId>], now: &[ChangeId]| {
            let drafts = drafts.iter().cloned().collect();
            let changes = stack.draft_changes(&stack.partition(cuts), &drafts);
            let groups = stack.partition(now).groups;
            let held = groups.iter().map(|group| stack.holds(group, &changes));
            held.collect::<Vec<_>>()
        };
        // Its cut is gone, so the tail has the changes.
        assert_eq!(drafts(&[change(2)], &[Some(change(2))], &[]), [true]);
        // A new cut splits the draft.
        let split = [change(1), change(2)];
        assert_eq!(
            drafts(&[change(2)], &[Some(change(2))], &split),
            [true, true, false]
        );
        // The cut moves down, so change 2 goes to the tail.
        assert_eq!(
            drafts(&[change(2)], &[Some(change(2))], &[change(1)]),
            [true, true]
        );
        assert_eq!(drafts(&[change(2)], &[None], &[change(1)]), [false, true]);
        // A cut at the head doesn't apply, but its change is there.
        assert_eq!(
            drafts(&[change(4)], &[Some(change(4))], &[change(1)]),
            [false, true]
        );
    }

    fn settings() -> MergeRules {
        MergeRules {
            role: ProjectRole::Maintainer,
            approvals_required: 1,
            checks_pass: true,
            no_conflicts: true,
            changes_signed: false,
            server_signed: true,
            admin_push: true,
        }
    }

    #[test]
    fn gates_block_on_drafts_above_and_report_unconfigured_checks() {
        let mut stack = linear();
        stack.commits[3].conflicted = true;
        stack.commits[1].signature = CommitSignature::Unsigned;
        let groups = stack.partition(&[change(1), change(2)]).groups;
        let statuses = [
            GroupStatus {
                draft: false,
                approvals: 1,
                total_approvals: 2,
            },
            GroupStatus {
                draft: true,
                approvals: 2,
                total_approvals: 2,
            },
            GroupStatus {
                draft: false,
                approvals: 1,
                total_approvals: 1,
            },
        ];
        let reports = gates(
            &stack,
            &groups,
            &statuses,
            &settings(),
            Some(ProjectRole::Admin),
            &[
                ChecksGate::not_configured(),
                ChecksGate::of(ChecksStatus::Passed),
                ChecksGate::not_configured(),
            ],
            &DependencyGate::default(),
            &ComplexityGate::default(),
        );

        let first = &reports[0];
        assert!(first.mergeable && first.is_next && first.role.satisfied);
        assert_eq!(first.checks.status, ChecksStatus::NotConfigured);
        assert_eq!(
            first.approvals,
            ApprovalGate {
                count: 1,
                total: 2,
                required: 1,
                satisfied: true,
            }
        );

        let second = &reports[1];
        assert!(second.draft && !second.is_next && !second.mergeable);
        assert!(!second.draft_above && !second.blocked_above);
        assert!(second.signatures.satisfied);
        assert_eq!(
            second.signatures.unverified_change_ids,
            [change(2).reverse_hex()]
        );

        let third = &reports[2];
        assert!(third.draft_above && !third.blocked_above && !third.mergeable);
        assert_eq!(
            third.conflicts,
            ConflictGate {
                enforced: true,
                conflicted_change_ids: vec![change(4).reverse_hex()],
                satisfied: false,
            }
        );
    }

    #[test]
    fn gates_check_role_approvals_and_signatures() {
        let mut stack = linear();
        stack.commits[0].signature = CommitSignature::Unsigned;
        let groups = stack.partition(&[change(1)]).groups;
        let statuses = [
            GroupStatus {
                draft: false,
                approvals: 0,
                total_approvals: 2,
            },
            GroupStatus {
                draft: false,
                approvals: 3,
                total_approvals: 3,
            },
        ];
        let settings = MergeRules {
            changes_signed: true,
            checks_pass: false,
            ..settings()
        };
        let no_dependencies = DependencyGate::default();

        let reports = gates(
            &stack,
            &groups,
            &statuses,
            &settings,
            Some(ProjectRole::Contributor),
            &[],
            &no_dependencies,
            &ComplexityGate::default(),
        );
        assert!(!reports[0].role.satisfied && !reports[0].approvals.satisfied);
        assert!(!reports[0].signatures.satisfied);
        assert_eq!(reports[0].checks.status, ChecksStatus::NotRequired);
        assert!(reports[1].approvals.satisfied && reports[1].signatures.satisfied);
        assert!(reports[1].blocked_above && !reports[1].mergeable);

        let anonymous = gates(
            &stack,
            &groups,
            &statuses,
            &settings,
            None,
            &[],
            &no_dependencies,
            &ComplexityGate::default(),
        );
        assert!(!anonymous[1].role.satisfied);
        let maintainer = gates(
            &stack,
            &groups[1..],
            &statuses[1..],
            &settings,
            Some(ProjectRole::Maintainer),
            &[],
            &no_dependencies,
            &ComplexityGate::default(),
        );
        assert!(maintainer[0].mergeable);
    }

    /// The target moved on, so the server would have to sign.
    #[test]
    fn a_stack_that_a_merge_rewrites_needs_a_rebase_where_only_users_sign() {
        let on_target = linear();
        let commits = on_target.commits.clone();
        let behind = Stack::new(commit(99), commit(4), commits);
        for (stack, server_signed, mergeable) in [
            (&on_target, false, true),
            (&behind, false, false),
            (&behind, true, true),
        ] {
            let groups = stack.partition(&[]).groups;
            let status = GroupStatus {
                draft: false,
                approvals: 1,
                total_approvals: 1,
            };
            let settings = MergeRules {
                changes_signed: true,
                server_signed,
                checks_pass: false,
                ..settings()
            };
            let reports = gates(
                stack,
                &groups,
                &[status],
                &settings,
                Some(ProjectRole::Admin),
                &[],
                &DependencyGate::default(),
                &ComplexityGate::default(),
            );
            assert_eq!(reports[0].mergeable, mergeable);
            assert_eq!(reports[0].signatures.needs_rebase, !mergeable);
        }
    }
}
