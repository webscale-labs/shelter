//! Server merges of proposals with auto-rebase (`agent-docs/proposals.md`, Section 4, write
//! path): `POST …/proposals/{n}/merge` and the `merge_proposal` and `preview_merge` RPCs.
//!
//! A merge lands the next `groups` merge groups `G_1..G_m` of a proposal on its target bookmark
//! and rebases the rest of the stack onto the new target, in one operation:
//!
//! 1. **Pre-flight**, under the project's [`indexer::lock`]: the indexer runs first
//!    ([`indexer::index_locked`], which also finishes leftover intents with [`recover`]), so the
//!    plan sees every push with its cuts reconciled. The proposal must be draft or open; its
//!    stack and gates come from one snapshot and the view of its operation
//!    ([`service::evaluate`]). A missing or conflicted target or source is
//!    `409 target_missing` / `source_missing`, an unreadable stack `409 not_mergeable`. The
//!    stack's head must be the request's `head_commit_id` (the head the caller saw), else
//!    `409 stale_state`. Each of `G_1..G_m` must be `mergeable` for the caller (approvals count
//!    only maintainers, and every proposal this one depends on must have merged,
//!    [`service::evaluate`]), else `409 not_mergeable` with the gate report of those groups as
//!    `details.groups`. A merge neither deletes nor moves a source bookmark that is the project's
//!    default one, that deploys, or that a release pins ([`Protected`]). A final merge leaves it
//!    where it is. With `delete_bookmark`, or for a part of the stack that would rewrite the
//!    bookmark, the merge is refused: `409 bookmark_in_use` for the default and deploy bookmarks,
//!    `409 bookmark_pinned` for a pinned one. `delete_bookmark` is also `409 bookmark_in_use` for a bookmark that another
//!    draft or open proposal uses.
//! 2. **Rewrite**, a job on the current snapshot under the revset timeout. Commits that already
//!    sit where they belong are kept: a group whose base is the target is fast-forwarded, so its
//!    commits (and signatures) stay; so does a root of the stack that has the target among its
//!    parents. What an earlier merge landed under other commit IDs, also as a squash, is no part of
//!    the stack ([`stack::load`]). With `rebase`, every other commit of the landed groups is
//!    rebased as jj does it ([`merges::rebase`], change IDs kept): a commit with no parent in the stack
//!    moves onto the target, the others onto their rewritten parents. A change that the target has
//!    already with the same content is left out ([`merges::landed`]), as jj does, which finds what
//!    landed without a record. It
//!    counts as landed with the commit that the target has, and when nothing else is left, the
//!    target stays and the merge only records that. With `squash`, each group
//!    becomes one new commit on the target whose tree is the 3-way merge of the target with the
//!    group's changes (its tip against the merged parents outside what lands), described by the
//!    request's `message` or the titles of its changes, authored by its first change's author.
//!    The rest of the stack is rebased onto the new target. When the target has all of the rest
//!    already, its groups land with the merge, and the proposal is merged. This always succeeds, recording per
//!    commit whether it came out conflicted. Rewritten commits name the merging user as
//!    committer. The server signs one ([`crate::server::server_signing`]) when every commit it
//!    replaces counted as signed in the project, so a merge never turns unsigned work into
//!    signed work. With `trunk_merge_no_conflicts`, a conflicted landed commit is
//!    `409 merge_conflict` (`details.paths`); with `trunk_merge_changes_signed` but not
//!    `trunk_merge_server_signed`, a merge that rewrites a landed commit is
//!    `409 signature_required`. The job's scratch session ends with it, so the job hands back
//!    the objects it wrote. A merge or rebase past the limits of [`merges`] is `422 too_complex`,
//!    and nothing lands; where the stack alone shows that, the gates already say so.
//! 3. **Publish**: the objects are packed and ingested, the intent is stored in
//!    `proposals.pending_merge` ([`PendingMerge`], G5), and one operation is published with
//!    [`Authority::Server`]: the target bookmark moves (compare-and-swap) to the new target; the
//!    source ref is always compare-and-swapped from the planned head, also when it stays (an
//!    anonymous proposal's `pr-N` moves to the new head, or is deleted after its final group; a
//!    bookmark source moves, unless it is protected, or is deleted after the final group with
//!    `delete_bookmark`). The old head and the original tip of each landed group are pinned, so
//!    the commits a merge replaced stay readable. A `STALE` target (a concurrent push to it) clears the intent and
//!    retries from step 1, at most [`ATTEMPTS`] times, then `409 stale_state`; a `STALE` source
//!    (the proposal moved) clears it and is `409 stale_state` at once. The intent then records
//!    the operation.
//! 4. **Finalize** ([`finalize`]), one transaction: the landed groups freeze (`merged`, order,
//!    strategy, merger, operation, base and head, change IDs), each commit that landed as another
//!    one, or that the rebase of the rest replaced, gets a [`proposal_landed_commit`] row, approvals of remaining commits
//!    that rebased without conflicts move to their new commits (`proposal_approvals` and `proposal_review_commits`), each
//!    group records a `group_merged` event, and the final group merges the proposal (`merged_at`,
//!    `last_op_seq`, a `state_changed` event, and with `close_issues` its linked issues close).
//!    The intent is cleared, and the projects of the proposals linked with this one have their
//!    live stamps touched ([`links::touch_linked`]). The indexer then runs with the merger as
//!    actor and records the operation's revision as `group_merged` ([`indexer`]).
//!
//!    A frozen group's fields mean exactly: `merged_base_commit_id` is the target before the
//!    group landed, `merged_head_commit_id` the target after it (the group's own tip for a
//!    fast-forward, its rebased tip for `rebase`, the squashed commit for `squash`), so
//!    `merged_base_commit_id..merged_head_commit_id` is exactly the commits the group put on
//!    the target; `merged_change_ids` are the group's original change IDs (reverse hex, oldest
//!    first), also for `squash`; `merged_op_seq` is the merge's operation.
//!
//! An error after the intent is stored may come after the operation was written, so [`recover`]
//! looks for it right away. If it landed and recovery finishes it, the merge succeeded; if not,
//! the error goes to the caller.
//!
//! A merge runs in its own task ([`uninterrupted`]), as does a whole set of them
//! ([`links::merge_set`]), so a client that disconnects or times out stops neither. The caller is
//! read again once the merge has its lock ([`auth::active_user`]): a ban or a lost role counts at
//! each merge of a set.
//!
//! A preview ([`preview`]) plans the same way (the job runs; gates, conflicts, and that the
//! server still has its current signing key are checked) and returns the [`MergeResult`] without
//! signing or publishing, so the IDs it gives rewritten commits are not those of the merge.
//!
//! [`recover`] finishes an intent that a crash or a failed publish left behind, whatever state
//! its proposal is in now, before every merge and every indexer run (so also at startup): if
//! the operation log holds an operation the server published (`client` `shelter-server`) that
//! moved the target bookmark from the intent's old target to its new one and the source ref
//! from the old head to the new one (or left it alone when it stays), the intent is finalized
//! with it, else it is dropped.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use chrono::Utc;
use jj_lib::backend::{CommitId, Signature};
use jj_lib::commit::Commit;
use jj_lib::commit_builder::CommitBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::{MutableRepo, ReadonlyRepo, Repo as _};
use jj_lib::rewrite::CommitRewriter;
use jj_lib::signing::SignBehavior;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait, EntityTrait,
    QueryFilter,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use shelter_proto::ObjectKind;
use shelter_proto::pack::PackWriter;
use shelter_proto::pb;
use shelter_proto::pb::ref_update_result::Outcome;
use tracing::Instrument as _;

use super::dto::{GateError, ProposalDetail};
use super::indexer;
use super::links;
use super::pins;
use super::rows;
use super::service;
use super::stack::{ChecksStatus, ComplexityGate, Group, MergeGates, Stack, StackCommit};
use crate::AppState;
use crate::server::auth;
use crate::server::entities::{
    issue, proposal, proposal_approval, proposal_issue, proposal_landed_commit,
    proposal_merge_group, proposal_review, proposal_review_commit, user,
};
use crate::server::enums::{
    IssueState, ProposalEventKind, ProposalGroupState, ProposalMergeStrategy, ProposalSourceKind,
    ProposalState,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::ingest::ingest_pack;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::project::SERVER_CLIENT;
use crate::server::projects;
use crate::server::push;
use crate::server::push::{Authority, PushContext};
use crate::server::reads::Memoized;
use crate::server::repo::jj_repo::{backend_err, jj_err};
use crate::server::repo::job;
use crate::server::repo::merges;
use crate::server::repo::merges::TooComplex;
use crate::server::repo::snapshot::Snapshot;
use crate::server::server_commit;
use crate::server::server_signing::{self, ServerSigner};
use crate::server::storage::ProjectPath;
use crate::server::typeid::{ProjectId, ProposalId, ProposalMergeGroupId, UserId};

/// Plans a merge publishes before it gives up on concurrent changes (`409 stale_state`).
pub const ATTEMPTS: usize = 3;

/// The body of `POST …/proposals/{n}/merge`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MergeRequest {
    /// The proposal head the caller saw (hex): a merge whose source ref is elsewhere by the time
    /// it plans is `409 stale_state`, never re-planned onto another head.
    pub head_commit_id: String,
    /// How many consecutive groups to land, from the next one; defaults to 1.
    pub groups: Option<u32>,
    /// Defaults to `rebase`.
    pub strategy: Option<ProposalMergeStrategy>,
    /// The description of the squashed commit (`squash` of one group only); defaults to the
    /// titles of the group's changes.
    pub message: Option<String>,
    /// Deletes a bookmark proposal's source bookmark when its final group lands; refused for
    /// the project's default bookmark and for a bookmark another draft or open proposal uses as
    /// its source or target (`409 bookmark_in_use`), and for one that a release pins
    /// (`409 bookmark_pinned`). An anonymous proposal's `pr-N` is always deleted then.
    #[serde(default)]
    pub delete_bookmark: bool,
    /// Closes the linked issues when the final group lands; defaults to true.
    pub close_issues: Option<bool>,
    /// Lands every unmerged group the plan finds, whatever `groups` says. Only a merge of a set
    /// asks for this ([`MergeRequest::whole`]).
    #[serde(skip)]
    whole: bool,
}

/// What the web asks of a merge: a [`MergeRequest`] without a squash message.
#[treat::schema(rename_all = "snake_case")]
pub struct MergeOptions {
    pub head_commit_id: String,
    pub groups: u32,
    pub strategy: ProposalMergeStrategy,
    pub delete_bookmark: bool,
    pub close_issues: bool,
}

impl From<MergeOptions> for MergeRequest {
    fn from(options: MergeOptions) -> Self {
        Self {
            head_commit_id: options.head_commit_id,
            groups: Some(options.groups),
            strategy: Some(options.strategy),
            message: None,
            delete_bookmark: options.delete_bookmark,
            close_issues: Some(options.close_issues),
            whole: false,
        }
    }
}

/// A commit a merge landed or rebased.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedCommit {
    /// Reverse hex.
    pub change_id: String,
    pub old_commit_id: String,
    /// The same as `old_commit_id` when the commit stayed.
    pub new_commit_id: String,
    pub conflicted: bool,
}

/// A group a merge landed.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedGroup {
    pub group_id: String,
    pub merge_order: i64,
    pub strategy: ProposalMergeStrategy,
    /// The target before the group landed.
    pub base_commit_id: String,
    /// The target after it landed.
    pub head_commit_id: String,
    /// The group's changes, oldest first.
    pub change_ids: Vec<String>,
    /// Each original commit and the commit it landed as (the squashed commit for `squash`).
    pub commits: Vec<MergedCommit>,
    /// Nothing was rewritten: the target moved forward to the group's own tip.
    pub fast_forward: bool,
}

/// The outcome of a merge, or its plan for a dry run.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeResult {
    pub dry_run: bool,
    /// The operation that published the merge; none for a dry run.
    pub op_seq: Option<i64>,
    /// The target bookmark's commit before and after the merge.
    pub old_target: String,
    pub new_target: String,
    pub merged_groups: Vec<MergedGroup>,
    /// The rest of the stack, rebased onto the new target, oldest first.
    pub remaining: Vec<MergedCommit>,
    /// The proposal after the merge (before it, for a dry run).
    pub proposal: ProposalDetail,
}

/// The intent of a merge in flight, stored in `proposals.pending_merge` between planning and
/// finalizing (G5): everything [`finalize`] needs, so a crash can be finished from it alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMerge {
    pub actor: UserId,
    pub strategy: ProposalMergeStrategy,
    /// The operation the merge was planned at; its own operation comes after.
    pub base_seq: u64,
    /// The operation that published it, once known.
    pub op_seq: Option<u64>,
    pub to_bookmark: String,
    /// Hex commit IDs of the target bookmark before and after.
    pub old_target: String,
    pub new_target: String,
    pub groups: Vec<PendingGroup>,
    pub remaining: Vec<PendingCommit>,
    /// The commits after the groups that the target has already as others, so that they don't
    /// remain. Intents from before it was stored have none.
    #[serde(default)]
    pub left_out: Vec<PendingCommit>,
    /// The last group lands: the proposal merges.
    pub final_merge: bool,
    pub close_issues: bool,
    /// The proposal's source ref, and whether it is a proposal ref (`pr-N`) or a bookmark.
    pub source_ref: String,
    pub source_is_proposal: bool,
    /// Hex commit IDs of the source ref before and after; `None` after: deleted.
    pub old_head: String,
    pub new_head: Option<String>,
}

/// A group of a [`PendingMerge`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGroup {
    pub group_id: ProposalMergeGroupId,
    pub merge_order: i32,
    pub base_commit_id: String,
    pub head_commit_id: String,
    pub change_ids: Vec<String>,
    pub commits: Vec<PendingCommit>,
    pub fast_forward: bool,
}

/// A commit of a [`PendingMerge`] (IDs as in [`MergedCommit`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingCommit {
    pub change_id: String,
    pub old_commit_id: String,
    pub new_commit_id: String,
    pub conflicted: bool,
}

impl From<&PendingCommit> for MergedCommit {
    fn from(commit: &PendingCommit) -> Self {
        Self {
            change_id: commit.change_id.clone(),
            old_commit_id: commit.old_commit_id.clone(),
            new_commit_id: commit.new_commit_id.clone(),
            conflicted: commit.conflicted,
        }
    }
}

impl PendingMerge {
    fn to_json(&self) -> ApiResult<serde_json::Value> {
        serde_json::to_value(self).map_err(ApiError::internal)
    }

    /// The kind of the source ref.
    fn source_kind(&self) -> pb::RefKind {
        if self.source_is_proposal {
            pb::RefKind::Proposal
        } else {
            pb::RefKind::Bookmark
        }
    }

    /// Whether `op` is the operation of this merge of proposal `#number`: the server published it,
    /// it moved the target bookmark from the old target to the new one, and it moved the source
    /// ref from the old head to the new one (or left it alone when the head stays). A merge whose
    /// changes had all landed before leaves the target alone, so only the description names it.
    fn matches(&self, op: &pb::StoredOperation, number: i32) -> bool {
        if op.client != SERVER_CLIENT {
            return false;
        }
        let hex = |target: Option<&pb::RefTarget>| {
            target
                .and_then(pb::RefTarget::as_normal)
                .map(|id| hex::encode(id))
        };
        let changed = |kind: pb::RefKind, name: &str| {
            op.changes
                .iter()
                .find(|change| change.kind() == kind && change.name == name)
        };
        let target = changed(pb::RefKind::Bookmark, &self.to_bookmark);
        let target_moved = if self.new_target == self.old_target {
            target.is_none() && op.description == description(number)
        } else {
            target.is_some_and(|change| {
                hex(change.old_target.as_ref()).as_deref() == Some(self.old_target.as_str())
                    && hex(change.new_target.as_ref()).as_deref() == Some(self.new_target.as_str())
            })
        };
        let source = changed(self.source_kind(), &self.source_ref);
        let source_moved = if self.new_head.as_deref() == Some(self.old_head.as_str()) {
            source.is_none()
        } else {
            source.is_some_and(|change| {
                hex(change.old_target.as_ref()).as_deref() == Some(self.old_head.as_str())
                    && hex(change.new_target.as_ref()) == self.new_head
            })
        };
        target_moved && source_moved
    }
}

/// Test hooks of the merge pipeline.
#[cfg(test)]
pub mod hooks {
    use std::collections::{HashMap, HashSet};
    use std::sync::LazyLock;

    use futures::future::BoxFuture;

    use crate::server::error::ApiResult;

    pub type Hook<T> = Box<dyn FnMut() -> BoxFuture<'static, T> + Send>;
    pub type BeforePublish = Hook<()>;
    pub type Hooks<T> = LazyLock<parking_lot::Mutex<HashMap<String, Hook<T>>>>;

    /// Runs right before a merge of the project at the key's path publishes its operation (after
    /// the intent is stored), e.g. to push concurrently.
    pub static BEFORE_PUBLISH: Hooks<()> = LazyLock::new(Default::default);

    /// Runs right after a merge of the project at the key's path published its operation, before
    /// anything records it. Its error is one that came after the operation was written.
    pub static AFTER_PUBLISH: Hooks<ApiResult<()>> = LazyLock::new(Default::default);

    /// The paths of the projects whose checks gate reads the recorded runs without a sandbox
    /// runner, which tests don't have.
    pub static CHECKS: LazyLock<parking_lot::Mutex<HashSet<String>>> =
        LazyLock::new(Default::default);

    /// Runs the hook at `key`, if there is one.
    pub(crate) async fn run<T>(hooks: &Hooks<T>, key: &str) -> Option<T> {
        let future = hooks.lock().get_mut(key).map(|hook| hook());
        match future {
            Some(future) => Some(future.await),
            None => None,
        }
    }
}

impl MergeRequest {
    /// Lands all remaining groups of a proposal at `head_commit_id` with `rebase`, as a merge of
    /// a set does: its linked issues close, and its source bookmark stays.
    pub(super) fn whole(head_commit_id: String) -> Self {
        Self {
            head_commit_id,
            whole: true,
            ..Self::default()
        }
    }

    fn strategy(&self) -> ProposalMergeStrategy {
        self.strategy.unwrap_or(ProposalMergeStrategy::Rebase)
    }

    fn count(&self) -> u32 {
        self.groups.unwrap_or(1)
    }

    /// Rejects a request that no plan can satisfy.
    fn check(&self) -> ApiResult<()> {
        let count = self.count();
        if count == 0 {
            return Err(ApiError::bad_request(
                "bad_groups",
                "a merge lands at least one group",
            ));
        }
        if self.message.is_some()
            && (self.strategy() != ProposalMergeStrategy::Squash || count != 1)
        {
            return Err(ApiError::bad_request(
                "bad_message",
                "a merge message describes the squashed commit of a single group",
            ));
        }
        Ok(())
    }
}

/// Plans the merge of the next `request.groups` groups of proposal `#number` as `caller` (steps
/// 1 and 2 of the module documentation) without publishing it.
pub async fn preview(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    request: MergeRequest,
) -> ApiResult<MergeResult> {
    request.check()?;
    let pending = {
        let (target, _guard) = service::locked(state, path).await?;
        indexer::index_locked(state, &target.project, &target.row.id, None).await?;
        plan(state, caller, &target, number, &request, None)
            .await?
            .pending
    };
    result(state, caller, path, number, pending, None).await
}

/// Merges the next `request.groups` groups of proposal `#number` as `caller` (see the module
/// documentation).
pub async fn merge(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    request: MergeRequest,
) -> ApiResult<MergeResult> {
    let (state, caller, path) = (state.clone(), caller.clone(), path.clone());
    uninterrupted(async move {
        let (pending, seq) = land(&state, &caller, &path, number, &request).await?;
        result(&state, &caller, &path, number, pending, Some(seq)).await
    })
    .await
}

/// Runs `work` in a task of its own, which goes on when the request that waits for it is dropped:
/// a merge doesn't stop between its operation and its rows, nor a set between two merges, nor a
/// change of a project between storage and its rows ([`crate::server::projects`]). A panic of
/// `work` goes on in the caller.
pub(crate) async fn uninterrupted<T: Send + 'static>(
    work: impl Future<Output = ApiResult<T>> + Send + 'static,
) -> ApiResult<T> {
    match tokio::spawn(work.in_current_span()).await {
        Ok(done) => done,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // The server is stopping.
            Err(err) => Err(ApiError::internal(err)),
        },
    }
}

/// [`merge`] without its [`MergeResult`], and not in a task of its own. It holds the project's
/// [`indexer::lock`], and no other, until it returns.
///
/// An error means that nothing landed, unless [`recover`] failed too right after the operation was
/// written. The merge is then finished before the next write or merge of the project.
pub(super) async fn land(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    request: &MergeRequest,
) -> ApiResult<(PendingMerge, u64)> {
    request.check()?;
    let (mut target, _guard) = service::locked(state, path).await?;
    let project_id = target.row.id.clone();
    let mut attempt = 1;
    loop {
        if attempt > 1 {
            // Its merge rules may have changed too.
            target = service::target(state, path).await?;
            if target.row.id != project_id {
                return Err(service::replaced(path));
            }
        }
        // Indexing first (which also finishes leftover intents) reconciles the cuts of every
        // push the plan is about to see.
        indexer::index_locked(state, &target.project, &project_id, None).await?;
        let caller = &auth::active_user(state, &caller.id).await?;
        let signer = Some(&state.signer);
        let plan = plan(state, caller, &target, number, request, signer).await?;
        match publish_and_finalize(state, &target.project, &project_id, &plan).await? {
            Published::Done(seq) => {
                let mut pending = plan.pending;
                pending.op_seq = Some(seq);
                tracing::info!(
                    project = %path,
                    number,
                    user = %caller.id,
                    seq,
                    groups = pending.groups.len(),
                    "merged proposal groups"
                );
                let actor = indexer::Actor {
                    op_seq: seq,
                    user: caller.id.clone(),
                };
                service::index(state, &target.project, &project_id, Some(&actor)).await;
                state.live.touch(path.as_str()).await;
                return Ok((pending, seq));
            }
            Published::TargetMoved if attempt < ATTEMPTS => attempt += 1,
            Published::TargetMoved => {
                return Err(ApiError::conflict(
                    "stale_state",
                    format!(
                        "the target of proposal #{number} kept changing during the merge; \
                         try again"
                    ),
                ));
            }
            Published::SourceMoved => {
                return Err(ApiError::conflict(
                    "stale_state",
                    format!("proposal #{number} changed during the merge; review it again"),
                ));
            }
        }
    }
}

/// The [`MergeResult`] of `pending`, published as `op_seq` (`None`: a preview).
async fn result(
    state: &AppState,
    caller: &user::Model,
    path: &ProjectPath,
    number: i32,
    pending: PendingMerge,
    op_seq: Option<u64>,
) -> ApiResult<MergeResult> {
    let proposal = service::detail(state, caller, path, number).await?;
    Ok(MergeResult {
        dry_run: op_seq.is_none(),
        op_seq: op_seq.map(saturating_i64),
        old_target: pending.old_target,
        new_target: pending.new_target,
        merged_groups: pending
            .groups
            .iter()
            .map(|group| MergedGroup {
                group_id: group.group_id.to_string(),
                merge_order: i64::from(group.merge_order),
                strategy: pending.strategy,
                base_commit_id: group.base_commit_id.clone(),
                head_commit_id: group.head_commit_id.clone(),
                change_ids: group.change_ids.clone(),
                commits: group.commits.iter().map(MergedCommit::from).collect(),
                fast_forward: group.fast_forward,
            })
            .collect(),
        remaining: pending.remaining.iter().map(MergedCommit::from).collect(),
        proposal,
    })
}

/// A planned merge: the intent, and what its operation publishes.
struct Plan {
    proposal_id: ProposalId,
    number: i32,
    pending: PendingMerge,
    /// The new objects, packed; empty when nothing was rewritten.
    pack: Bytes,
    updates: Vec<(pb::RefKind, pb::RefUpdate)>,
    pins: Vec<Bytes>,
    context: PushContext,
    /// The rewritten commits that the server signed.
    signed: Vec<server_signing::Signed>,
}

fn bytes_of(id: &CommitId) -> Bytes {
    Bytes::copy_from_slice(id.as_bytes())
}

fn normal(id: &CommitId) -> Option<pb::RefTarget> {
    Some(pb::RefTarget::normal(bytes_of(id)))
}

/// Pre-flight and rewrite (steps 1 and 2). Without a `signer`, rewritten commits stay unsigned.
async fn plan(
    state: &AppState,
    caller: &user::Model,
    target: &service::Target,
    number: i32,
    request: &MergeRequest,
    signer: Option<&Arc<ServerSigner>>,
) -> ApiResult<Plan> {
    target.project.refresh().await?;
    let row = service::find(state, target, number).await?;
    service::ensure_mutable(&row, true)?;
    let inputs = service::Inputs::load(state, target, caller).await?;
    let loaded = service::load(state, target, &inputs, row).await?;
    plan_loaded(state, caller, target, &inputs, &loaded, request, signer).await
}

/// Plans the merge `request` of the proposal `loaded`, which the caller evaluated, and throws
/// the plan away: an error says why it can't merge.
pub(super) async fn check(
    state: &AppState,
    caller: &user::Model,
    target: &service::Target,
    inputs: &service::Inputs,
    loaded: &service::Loaded,
    request: &MergeRequest,
) -> ApiResult<()> {
    service::ensure_mutable(&loaded.row, true)?;
    plan_loaded(state, caller, target, inputs, loaded, request, None).await?;
    Ok(())
}

/// [`plan`] of a draft or open proposal evaluated with `inputs`.
async fn plan_loaded(
    state: &AppState,
    caller: &user::Model,
    target: &service::Target,
    inputs: &service::Inputs,
    loaded: &service::Loaded,
    request: &MergeRequest,
    signer: Option<&Arc<ServerSigner>>,
) -> ApiResult<Plan> {
    let strategy = request.strategy();
    let project = &target.project;
    let base_seq = inputs.view.op_seq;
    let service::Loaded {
        row,
        groups,
        evaluation,
        ..
    } = loaded;
    let number = row.number;
    let snapshot = &inputs.snapshot;
    let proposal = &row.proposal;
    let unreadable = || {
        ApiError::conflict(
            "not_mergeable",
            format!("the stack of proposal #{number} cannot be read"),
        )
    };
    match evaluation.gate_error {
        Some(GateError::StackUnavailable) => return Err(unreadable()),
        Some(missing) => return Err(service::gate_error(missing, row)),
        None => {}
    }
    let (Some(stack), Some(partition)) = (&evaluation.stack, &evaluation.partition) else {
        return Err(unreadable());
    };
    if stack.head().hex() != request.head_commit_id.to_ascii_lowercase() {
        return Err(ApiError::conflict(
            "stale_state",
            format!(
                "proposal #{number} is at {} now, not {}; review it again",
                stack.head().hex(),
                request.head_commit_id
            ),
        ));
    }
    let count = if request.whole {
        partition.groups.len()
    } else {
        usize::try_from(request.count()).unwrap_or(usize::MAX)
    };
    if count > partition.groups.len() {
        return Err(ApiError::bad_request(
            "bad_groups",
            format!(
                "proposal #{number} has {} unmerged groups, not {count}",
                partition.groups.len()
            ),
        ));
    }
    let landed = &partition.groups[..count];
    let gates = evaluation.gates.get(..count).unwrap_or_default();
    if gates.len() < count || gates.iter().any(|gates| !gates.mergeable) {
        let reasons: Vec<String> = gates
            .iter()
            .enumerate()
            .filter(|(_, gates)| !gates.mergeable)
            .map(|(index, gates)| format!("group {}: {}", index + 1, blockers(gates).join(", ")))
            .collect();
        let message = if reasons.is_empty() {
            format!("proposal #{number} is not ready to merge")
        } else {
            format!(
                "proposal #{number} is not ready to merge: {}",
                reasons.join("; ")
            )
        };
        return Err(
            ApiError::conflict("not_mergeable", message).with_details(json!({ "groups": gates }))
        );
    }
    let row_id = |group: &Group| {
        let found = service::row_of(groups, group).ok_or_else(|| {
            ApiError::internal(format!("proposal #{number} lacks the row of a merge group"))
        })?;
        Ok::<_, ApiError>(found.id.clone())
    };
    let mut group_rows = landed.iter().map(row_id).collect::<ApiResult<Vec<_>>>()?;
    if count == partition.groups.len() && request.delete_bookmark {
        ensure_deletable(state, target, number, proposal).await?;
    }

    let settings = &inputs.rules;
    state.signer.ensure_current(&state.db).await?;
    let signing = signer.map(|signer| SigningPlan {
        signer: signer.clone(),
        verified: stack
            .commits()
            .iter()
            .map(|commit| commit.is_verified(settings.server_signed))
            .collect(),
    });
    let rewritten = rewrite(
        snapshot,
        stack,
        landed,
        strategy,
        request.message.clone(),
        server_commit::signature(state, caller).await?,
        signing,
    )
    .await?;
    if settings.no_conflicts && !rewritten.conflicts.is_empty() {
        return Err(ApiError::conflict(
            "merge_conflict",
            format!(
                "landing proposal #{number} conflicts in {}",
                rewritten.conflicts.join(", ")
            ),
        )
        .with_details(json!({
            "paths": rewritten.conflicts,
            "truncated": rewritten.conflicts_truncated,
        })));
    }
    if settings.changes_signed && !settings.server_signed && rewritten.rewrote_landed {
        return Err(ApiError::conflict(
            "signature_required",
            format!(
                "the project requires changes signed with users' own keys, and merging proposal \
                 #{number} would rewrite them; rebase it onto {} and push it again",
                proposal.to_bookmark
            ),
        ));
    }
    let signed = signed_commits(stack, &rewritten.signed);

    let merged_before = groups
        .iter()
        .filter(|group| group.state == ProposalGroupState::Merged)
        .count();
    // Also when the target turns out to have all of the other groups: they land with this merge.
    let final_merge = rewritten.remaining.is_empty();
    let mut merged = rewritten.groups;
    if final_merge {
        let mut left_out = rewritten.left_out.iter().cloned();
        for group in &partition.groups[count..] {
            group_rows.push(row_id(group)?);
            merged.push(LandedGroup {
                base: rewritten.new_target.clone(),
                head: rewritten.new_target.clone(),
                commits: left_out.by_ref().take(group.commits.len()).collect(),
                fast_forward: false,
            });
        }
        if count < partition.groups.len() && request.delete_bookmark {
            ensure_deletable(state, target, number, proposal).await?;
        }
    }
    let delete_source = final_merge
        && (proposal.source_kind == ProposalSourceKind::Anonymous || request.delete_bookmark);
    let old_head = stack.head().clone();
    let mut new_head = rewritten
        .new_head
        .clone()
        .unwrap_or_else(|| rewritten.new_target.clone());
    if !delete_source
        && new_head != old_head
        && let Some(protected) = protected_source(target, proposal).await?
    {
        if !final_merge {
            let why = "and merging only a part would rewrite it; merge all of it, or propose \
                       the changes from another bookmark";
            return Err(protected.refusal(&proposal.source_ref, why));
        }
        new_head = old_head.clone();
    }
    let pending = PendingMerge {
        actor: caller.id.clone(),
        strategy,
        base_seq,
        op_seq: None,
        to_bookmark: proposal.to_bookmark.clone(),
        old_target: stack.base().hex(),
        new_target: rewritten.new_target.hex(),
        groups: merged
            .iter()
            .zip(&partition.groups)
            .zip(group_rows)
            .enumerate()
            .map(
                |(index, ((group, partition_group), group_id))| PendingGroup {
                    group_id,
                    merge_order: i32::try_from(merged_before + index + 1).unwrap_or(i32::MAX),
                    base_commit_id: group.base.hex(),
                    head_commit_id: group.head.hex(),
                    change_ids: stack
                        .group_commits(partition_group)
                        .iter()
                        .map(|commit| commit.change_id.reverse_hex())
                        .collect(),
                    commits: group.commits.clone(),
                    fast_forward: group.fast_forward,
                },
            )
            .collect(),
        remaining: rewritten.remaining,
        left_out: if final_merge {
            Vec::new()
        } else {
            rewritten.left_out
        },
        final_merge,
        close_issues: request.close_issues.unwrap_or(true),
        source_ref: proposal.source_ref.clone(),
        source_is_proposal: proposal.source_kind == ProposalSourceKind::Anonymous,
        old_head: old_head.hex(),
        new_head: (!delete_source).then(|| new_head.hex()),
    };

    // The source ref is always compare-and-swapped, also when its head stays: a push to it after
    // the plan makes the merge stale instead of landing commits nobody approved.
    let updates = vec![
        (
            pb::RefKind::Bookmark,
            pb::RefUpdate {
                name: proposal.to_bookmark.clone(),
                expected: normal(stack.base()),
                new_target: normal(&rewritten.new_target),
                force: false,
            },
        ),
        (
            rows::source_kind(proposal),
            pb::RefUpdate {
                name: proposal.source_ref.clone(),
                expected: normal(&old_head),
                new_target: if delete_source {
                    None
                } else {
                    normal(&new_head)
                },
                force: false,
            },
        ),
    ];
    let mut pins = vec![bytes_of(&old_head)];
    for group in landed {
        if let Some(tip) = stack.tip(group) {
            pins.push(bytes_of(&tip.commit_id));
        }
    }
    let mut context = PushContext {
        always_record: true,
        ..PushContext::default()
    };
    context
        .target_bookmarks
        .insert(proposal.to_bookmark.clone());
    if proposal.source_kind == ProposalSourceKind::Bookmark {
        context.source_bookmarks.insert(proposal.source_ref.clone());
    }
    let pack = if rewritten.objects.is_empty() {
        Bytes::new()
    } else {
        let level = project.limits().compression_level;
        let mut writer = PackWriter::new();
        for (kind, id, payload) in &rewritten.objects {
            writer.push_object(*kind, id, payload, None, level)?;
        }
        Bytes::from(writer.finish_to_vec().0)
    };
    Ok(Plan {
        proposal_id: proposal.id.clone(),
        number,
        pending,
        pack,
        updates,
        pins,
        context,
        signed,
    })
}

/// The records of the commits that the server signed: `signed` holds each with the commits of
/// `stack` it replaces, whose originals it takes over.
fn signed_commits(
    stack: &Stack,
    signed: &[(CommitId, Range<usize>)],
) -> Vec<server_signing::Signed> {
    signed
        .iter()
        .map(|(id, range)| server_signing::Signed {
            commit_id: id.hex(),
            originals: server_signing::distinct(
                stack.commits()[range.clone()]
                    .iter()
                    .flat_map(|commit| commit.signature.originals())
                    .collect(),
            ),
        })
        .collect()
}

/// Why a merge leaves its source bookmark where it is. Only a merge into such a bookmark, and a
/// push that its rules allow, may change it ([`push`]).
pub(super) enum Protected {
    /// It is the project's default bookmark.
    Default,
    /// Pushes to it run the project's effects.
    Deploy,
    /// The releases with these tags pin it.
    Pinned(Vec<String>),
}

impl Protected {
    /// The refusal to delete or rewrite `bookmark`. `why` ends the message.
    fn refusal(&self, bookmark: &str, why: &str) -> ApiError {
        match self {
            Self::Default => push::default_bookmark_in_use(bookmark, why),
            Self::Deploy => push::deploy_bookmark_in_use(bookmark, why),
            Self::Pinned(tags) => push::bookmark_pinned(bookmark, tags, why),
        }
    }
}

/// Whether the source bookmark of `proposal` is protected. [`push::publish`] checks it again when
/// it writes the operation.
pub(super) async fn protected_source(
    target: &service::Target,
    proposal: &proposal::Model,
) -> ApiResult<Option<Protected>> {
    if proposal.source_kind != ProposalSourceKind::Bookmark {
        return Ok(None);
    }
    if proposal.source_ref == target.row.default_bookmark {
        return Ok(Some(Protected::Default));
    }
    let project = &target.project;
    let deploy = project.storage.deploy_bookmarks(project.id).await?;
    if deploy.contains(&proposal.source_ref) {
        return Ok(Some(Protected::Deploy));
    }
    let mut pinned = project.storage.pinned_bookmarks(project.id).await?;
    Ok(pinned.remove(&proposal.source_ref).map(Protected::Pinned))
}

/// Fails if a merge of proposal `#number` can't delete its source bookmark: it is [`Protected`] or
/// another proposal uses it.
async fn ensure_deletable(
    state: &AppState,
    target: &service::Target,
    number: i32,
    proposal: &proposal::Model,
) -> ApiResult<()> {
    if proposal.source_kind != ProposalSourceKind::Bookmark {
        return Ok(());
    }
    if let Some(protected) = protected_source(target, proposal).await? {
        return Err(protected.refusal(&proposal.source_ref, "so merging can't delete it"));
    }
    ensure_unused(state, target, number, &proposal.source_ref).await
}

/// Fails with `409 bookmark_in_use` if a draft or open proposal other than `#number` uses
/// `bookmark` as its source or target.
async fn ensure_unused(
    state: &AppState,
    target: &service::Target,
    number: i32,
    bookmark: &str,
) -> ApiResult<()> {
    let active = rows::active(&state.db, &target.row.id).await?;
    if let Some(other) = active.iter().find(|other| {
        other.number != number
            && (other.proposal.to_bookmark == bookmark || other.proposes_bookmark(bookmark))
    }) {
        return Err(ApiError::conflict(
            "bookmark_in_use",
            format!(
                "proposal #{} uses {bookmark}, so merging #{number} cannot delete it",
                other.number
            ),
        ));
    }
    Ok(())
}

/// Why a group's gates fail, for a `not_mergeable` message.
fn blockers(gates: &MergeGates) -> Vec<Cow<'static, str>> {
    let mut reasons: Vec<Cow<'static, str>> = Vec::new();
    if !gates.role.satisfied {
        reasons.push(format!("needs the {} role", gates.role.required.as_str()).into());
    }
    if !gates.approvals.satisfied {
        reasons.push(
            format!(
                "has {} of {} approvals by maintainers",
                gates.approvals.count, gates.approvals.required
            )
            .into(),
        );
    }
    if !gates.checks.satisfied {
        reasons.push(
            match gates.checks.status {
                ChecksStatus::Missing => "has no passing check of this exact candidate",
                ChecksStatus::Pending => "is waiting for its check to finish",
                _ => "failed its check",
            }
            .into(),
        );
    }
    if !gates.conflicts.satisfied {
        reasons.push("has conflicted changes".into());
    }
    if !gates.signatures.satisfied {
        reasons.push(if gates.signatures.unverified_change_ids.is_empty() {
            "needs a rebase that only its signers can make".into()
        } else {
            "has changes without an accepted signature".into()
        });
    }
    if !gates.dependencies.satisfied {
        let hidden = match gates.dependencies.hidden {
            0 => None,
            1 => Some("one in a private project".to_owned()),
            hidden => Some(format!("{hidden} in private projects")),
        };
        let unmerged: Vec<String> = gates
            .dependencies
            .unmerged
            .iter()
            .map(|dependency| {
                format!(
                    "{}#{} ({})",
                    dependency.path,
                    dependency.number,
                    dependency.state.as_str()
                )
            })
            .chain(hidden)
            .collect();
        reasons.push(
            format!(
                "depends on proposals that have not merged: {}",
                unmerged.join(", ")
            )
            .into(),
        );
    }
    if !gates.complexity.satisfied {
        reasons.push("is too complex to rebase here".into());
    }
    if gates.draft {
        reasons.push("is a draft".into());
    }
    if gates.draft_above {
        reasons.push("follows a draft group".into());
    }
    if gates.blocked_above {
        reasons.push("follows a group that is not ready".into());
    }
    if reasons.is_empty() {
        reasons.push("has no changes".into());
    }
    reasons
}

/// A landed group, as the rewrite job leaves it.
struct LandedGroup {
    base: CommitId,
    head: CommitId,
    commits: Vec<PendingCommit>,
    fast_forward: bool,
}

/// How a merge signs the commits it rewrites.
struct SigningPlan {
    signer: Arc<ServerSigner>,
    /// Whether each commit of the stack counts as signed in the project.
    verified: Vec<bool>,
}

impl SigningPlan {
    /// The key for a commit that replaces the commits `replaced` of the stack.
    fn signer(&self, replaced: Range<usize>) -> Option<&Arc<ServerSigner>> {
        self.verified[replaced]
            .iter()
            .all(|&verified| verified)
            .then_some(&self.signer)
    }
}

/// What the rewrite job did.
struct Rewritten {
    groups: Vec<LandedGroup>,
    remaining: Vec<PendingCommit>,
    /// The commits after the landed groups that the target has already as others.
    left_out: Vec<PendingCommit>,
    new_target: CommitId,
    /// The rewritten head; none when nothing remains.
    new_head: Option<CommitId>,
    /// Conflicted paths of the landed commits, sorted.
    conflicts: Vec<String>,
    conflicts_truncated: bool,
    /// A landed commit was rewritten (not fast-forwarded).
    rewrote_landed: bool,
    /// The commits the server signed, each with the commits of the stack it replaces.
    signed: Vec<(CommitId, Range<usize>)>,
    /// The objects the job wrote: `(kind, id, payload)`.
    objects: Vec<(ObjectKind, Bytes, Bytes)>,
}

fn pending_commit(old: &Commit, new: &Commit) -> PendingCommit {
    PendingCommit {
        change_id: old.change_id().reverse_hex(),
        old_commit_id: old.id().hex(),
        new_commit_id: new.id().hex(),
        conflicted: new.has_conflict(),
    }
}

/// Lands `landed` (the first groups of `stack`) and rebases the rest, as a job on `snapshot`
/// (step 2 of the module documentation).
async fn rewrite(
    snapshot: &Snapshot,
    stack: &Stack,
    landed: &[Group],
    strategy: ProposalMergeStrategy,
    message: Option<String>,
    committer: Signature,
    signing: Option<SigningPlan>,
) -> ApiResult<Rewritten> {
    let rewritten = rewrite_now(
        snapshot, stack, landed, strategy, message, committer, signing,
    );
    match strategy {
        ProposalMergeStrategy::Rebase => remembered(snapshot, stack, rewritten).await,
        // It merges the groups as a whole, which may work where a rebase doesn't.
        ProposalMergeStrategy::Squash => rewritten.await,
    }
}

async fn rewrite_now(
    snapshot: &Snapshot,
    stack: &Stack,
    landed: &[Group],
    strategy: ProposalMergeStrategy,
    message: Option<String>,
    committer: Signature,
    signing: Option<SigningPlan>,
) -> ApiResult<Rewritten> {
    let project = snapshot.project().clone();
    let repo = snapshot.repo().clone();
    let ids: Vec<CommitId> = stack
        .commits()
        .iter()
        .map(|commit| commit.commit_id.clone())
        .collect();
    let ranges: Vec<Range<usize>> = landed.iter().map(|group| group.commits.clone()).collect();
    let landed_before = stack.landed().clone();
    let base = stack.base().clone();
    let limits = project.limits();
    let (timeout, max_paths) = (limits.revset_timeout, limits.max_conflicted_paths);
    job::run(&project, Some(timeout), move || {
        futures::executor::block_on(async move {
            let store = repo.store().clone();
            let mut tx = repo.start_transaction();
            let mut_repo = tx.repo_mut();
            let mut replay = Replay::new(&repo, &base, &ids, &landed_before);
            let mut target = base.clone();
            let mut groups = Vec::with_capacity(ranges.len());
            let mut landed_new: Vec<Commit> = Vec::new();
            let mut signed: Vec<(CommitId, Range<usize>)> = Vec::new();
            let signer_of = |replaced: Range<usize>| signing.as_ref()?.signer(replaced);
            for range in &ranges {
                let group_base = target.clone();
                let mut old_commits = Vec::with_capacity(range.len());
                for id in &ids[range.clone()] {
                    old_commits.push(store.get_commit_async(id).await.map_err(backend_err)?);
                }
                let mut commits = Vec::with_capacity(range.len());
                let mut fast_forward = true;
                match strategy {
                    ProposalMergeStrategy::Rebase => {
                        for (index, old) in range.clone().zip(&old_commits) {
                            let signer = signer_of(index..index + 1);
                            let replayed = replay
                                .rebase(mut_repo, old, &group_base, &committer, signer)
                                .await?;
                            match replayed {
                                Replayed::New(new) => {
                                    fast_forward = false;
                                    if signer.is_some() {
                                        signed.push((new.id().clone(), index..index + 1));
                                    }
                                    commits.push(pending_commit(old, &new));
                                    landed_new.push(new);
                                }
                                Replayed::Kept => commits.push(pending_commit(old, old)),
                                Replayed::Landed(before) => {
                                    fast_forward = false;
                                    commits.push(pending_commit(old, &before));
                                }
                            }
                        }
                        let tip = old_commits.last().map(Commit::id).unwrap_or(&group_base);
                        target = replay.now(tip).clone();
                    }
                    ProposalMergeStrategy::Squash => {
                        let signer = signer_of(range.clone());
                        let before = replay.landed_before(&old_commits).await?;
                        let left: Vec<Commit> = (old_commits.iter())
                            .filter(|old| !before.contains_key(old.id()))
                            .cloned()
                            .collect();
                        let new = if left.is_empty() {
                            None
                        } else {
                            squash(
                                mut_repo,
                                &left,
                                &group_base,
                                message.as_deref(),
                                &committer,
                                signer,
                            )
                            .await?
                        };
                        if let Some(new) = &new {
                            target = new.id().clone();
                            if signer.is_some() {
                                signed.push((target.clone(), range.clone()));
                            }
                        } else if let Some(tip) = left.last() {
                            target = tip.id().clone();
                        }
                        fast_forward = new.is_none() && before.is_empty();
                        for old in &old_commits {
                            let landed = before.get(old.id()).or(new.as_ref());
                            commits.push(pending_commit(old, landed.unwrap_or(old)));
                            replay.now.insert(old.id().clone(), target.clone());
                        }
                        landed_new.extend(new);
                    }
                }
                groups.push(LandedGroup {
                    base: group_base,
                    head: target.clone(),
                    commits,
                    fast_forward,
                });
            }

            let end = ranges.last().map_or(0, |range| range.end);
            let mut remaining = Vec::with_capacity(ids.len() - end);
            let mut left_out = Vec::new();
            for (index, id) in ids.iter().enumerate().skip(end) {
                let old = store.get_commit_async(id).await.map_err(backend_err)?;
                let signer = signer_of(index..index + 1);
                let replayed = replay
                    .rebase(mut_repo, &old, &target, &committer, signer)
                    .await?;
                match replayed {
                    Replayed::New(new) => {
                        if signer.is_some() {
                            signed.push((new.id().clone(), index..index + 1));
                        }
                        remaining.push(pending_commit(&old, &new));
                    }
                    Replayed::Kept => remaining.push(pending_commit(&old, &old)),
                    // It is no part of the proposal any more.
                    Replayed::Landed(before) => left_out.push(pending_commit(&old, &before)),
                }
            }
            let new_head = ids[end..].last().map(|head| replay.now(head).clone());

            let mut paths = BTreeSet::new();
            let mut truncated = false;
            for commit in landed_new.iter().filter(|commit| commit.has_conflict()) {
                merges::check_width(&commit.tree())
                    .await
                    .map_err(backend_err)?;
                for (path, _) in commit.tree().conflicts() {
                    job::check()?;
                    if paths.len() == max_paths {
                        truncated = true;
                        break;
                    }
                    paths.insert(path.as_internal_file_string().to_owned());
                }
            }
            let objects = job::current()
                .map(|job| job.scratch().objects())
                .unwrap_or_default();
            Ok(Rewritten {
                rewrote_landed: !landed_new.is_empty(),
                groups,
                remaining,
                left_out,
                new_target: target,
                new_head,
                conflicts: paths.into_iter().collect(),
                conflicts_truncated: truncated,
                signed,
                objects,
            })
        })
    })
    .await
}

/// Checks whether the uncut stack is conflicted on its target, without publishing any objects.
pub(super) async fn preview_conflicts(snapshot: &Snapshot, stack: &Stack) -> ApiResult<bool> {
    if stack.commits().iter().any(|commit| commit.conflicted) {
        return Ok(true);
    }
    let ids: Vec<_> = stack
        .commits()
        .iter()
        .map(|commit| commit.commit_id.clone())
        .collect();
    let base = stack.base().clone();
    let landed = stack.landed().clone();
    let repo = snapshot.repo().clone();
    let project = snapshot.project();
    let rebased = job::run(project, Some(project.limits().revset_timeout), move || {
        futures::executor::block_on(async {
            let mut tx = repo.start_transaction();
            let mut replay = Replay::new(&repo, &base, &ids, &landed);
            for id in &ids {
                job::check()?;
                let old = repo
                    .store()
                    .get_commit_async(id)
                    .await
                    .map_err(backend_err)?;
                let replayed = replay
                    .rebase(tx.repo_mut(), &old, &base, old.committer(), None)
                    .await?;
                if let Replayed::New(new) = replayed
                    && new.has_conflict()
                {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    });
    remembered(snapshot, stack, rebased).await
}

/// Whether a merge can rebase `stack`: not if the parents of one of its changes are too complex to
/// merge ([`merges::too_complex`]). It can if it keeps every commit. A rebase that turned out too
/// complex on the way ([`remembered`]) is no gate, since a squash may still work.
pub(super) async fn complexity(snapshot: &Snapshot, stack: &Stack) -> ApiResult<ComplexityGate> {
    let is_merge = |commit: &StackCommit| commit.parents.len() > 1;
    if stack.keeps_commits() {
        return Ok(ComplexityGate::default());
    }
    let mut complex = Vec::new();
    if stack.commits().iter().any(is_merge) {
        // What landed before leaves the stack once its merge is recorded, not when the refs move.
        let args = (stack.base().hex(), stack.head().hex(), stack.len());
        let memoized = Memoized::at(snapshot);
        let found = memoized.read("complex_merges", &args, async {
            let (ids, changes): (Vec<_>, Vec<_>) = (stack.commits().iter())
                .filter(|commit| is_merge(commit))
                .map(|commit| (commit.commit_id.clone(), commit.change_id.reverse_hex()))
                .unzip();
            let repo = snapshot.repo().clone();
            let project = snapshot.project();
            let timeout = project.limits().revset_timeout;
            let found = job::run(project, Some(timeout), move || {
                futures::executor::block_on(merges::too_complex(repo.as_ref(), &ids))
                    .map_err(backend_err)
            });
            let found = found.await?;
            Ok::<Vec<String>, ApiError>(
                (changes.into_iter().zip(found))
                    .filter_map(|(change, complex)| complex.then_some(change))
                    .collect(),
            )
        });
        complex = found.await?;
    }
    Ok(ComplexityGate {
        satisfied: complex.is_empty(),
        complex_change_ids: complex,
    })
}

fn refused_key(stack: &Stack) -> (CommitId, CommitId, usize) {
    (stack.base().clone(), stack.head().clone(), stack.len())
}

/// Runs `rebase`, which rebases all of `stack`, unless it was refused as too complex before, which
/// is remembered: how large the files are and how their lines differ only shows on the way.
async fn remembered<T>(
    snapshot: &Snapshot,
    stack: &Stack,
    rebase: impl Future<Output = ApiResult<T>>,
) -> ApiResult<T> {
    let refused = &snapshot.project().caches().refused_rebases;
    let before = refused.lock().get(&refused_key(stack)).copied();
    if let Some(reason) = before {
        return Err(reason.into());
    }
    let result = rebase.await;
    if let Some(reason) = result.as_ref().err().and_then(TooComplex::of_api) {
        refused.lock().put(refused_key(stack), reason);
    }
    result
}

/// What [`Replay::rebase`] did with a commit.
enum Replayed {
    /// Its parents stay the same, so it is kept as it is.
    Kept,
    New(Commit),
    /// The target has its change already, as this commit, so it is left out.
    Landed(Commit),
}

/// Moves the commits of a stack onto its target, parents first.
struct Replay<'a> {
    /// Before the merge.
    repo: &'a ReadonlyRepo,
    /// The target before the merge.
    base: &'a CommitId,
    in_stack: HashSet<&'a CommitId>,
    /// [`Stack::landed`]: what isn't in the stack because the target has it as another commit.
    landed: &'a HashMap<CommitId, CommitId>,
    /// What each commit that isn't kept became, for its children and the refs on it. For one
    /// that is left out, that is what became of its parent.
    now: HashMap<CommitId, CommitId>,
}

impl<'a> Replay<'a> {
    fn new(
        repo: &'a ReadonlyRepo,
        base: &'a CommitId,
        stack: &'a [CommitId],
        landed: &'a HashMap<CommitId, CommitId>,
    ) -> Self {
        Self {
            repo,
            base,
            in_stack: stack.iter().collect(),
            landed,
            now: HashMap::new(),
        }
    }

    /// What the commit `id` of the stack is now.
    fn now<'b>(&'b self, id: &'b CommitId) -> &'b CommitId {
        self.now.get(id).unwrap_or(id)
    }

    /// Rebases `old` onto what its parents in the stack are now, or onto `onto` when it has no
    /// parent in the stack; parents outside the stack stay, unless they are ancestors of the
    /// others. For a parent that landed as another commit, `onto` has that one, so it takes its place.
    /// It is kept when its parents stay the same; also a root that already has `onto`
    /// among its parents (its other parents are outside the stack, so ancestors of `onto`): it
    /// already sits on the target. It is left out when the target has its change already
    /// ([`merges::landed`]), unless its children would then get several parents in place of it.
    /// `signer` signs a new commit.
    async fn rebase(
        &mut self,
        mut_repo: &mut MutableRepo,
        old: &Commit,
        onto: &CommitId,
        committer: &Signature,
        signer: Option<&Arc<ServerSigner>>,
    ) -> ApiResult<Replayed> {
        if let Some(before) = self.recorded(old).await? {
            self.now.insert(old.id().clone(), onto.clone());
            return Ok(Replayed::Landed(before));
        }
        let parents = old.parent_ids();
        let mut new_parents: Vec<CommitId> = Vec::with_capacity(parents.len());
        let moves = |parent| self.in_stack.contains(parent) || self.landed.contains_key(parent);
        if parents.iter().any(moves) {
            for parent in parents {
                let parent = if self.landed.contains_key(parent) {
                    onto
                } else {
                    self.now(parent)
                };
                if !new_parents.contains(parent) {
                    new_parents.push(parent.clone());
                }
            }
        } else if parents.contains(onto) {
            return Ok(Replayed::Kept);
        } else {
            new_parents.push(onto.clone());
        }
        if new_parents == parents {
            return Ok(Replayed::Kept);
        }
        let mut rewriter = CommitRewriter::new(mut_repo, old.clone(), new_parents);
        if rewriter.new_parents().len() > 1 {
            rewriter.simplify_ancestor_merge().await.map_err(jj_err)?;
        }
        if !rewriter.parents_changed() {
            return Ok(Replayed::Kept);
        }
        let new_parents = rewriter.new_parents().to_vec();
        if let [parent] = new_parents.as_slice()
            && let Some(before) =
                (merges::landed(self.repo, self.base, old).await).map_err(backend_err)?
        {
            self.now.insert(old.id().clone(), parent.clone());
            return Ok(Replayed::Landed(before));
        }
        let builder = merges::rebase(mut_repo, old, new_parents)
            .await
            .map_err(backend_err)?
            .set_committer(committer.clone());
        let new = write(builder, signer).await?;
        self.now.insert(old.id().clone(), new.id().clone());
        Ok(Replayed::New(new))
    }

    /// The commit that a merge landed for `commit`, if the target has it. The stack only holds such a
    /// commit when all of it landed ([`Stack::is_landed`]).
    async fn recorded(&self, commit: &Commit) -> ApiResult<Option<Commit>> {
        let Some(landed) = self.landed.get(commit.id()) else {
            return Ok(None);
        };
        let landed = self.repo.store().get_commit_async(landed).await;
        Ok(Some(landed.map_err(backend_err)?))
    }

    /// The commits of `group` (parents first) that a squash of it leaves out, each with the commit
    /// that landed its change before ([`merges::landed`]). The squash starts from the trees of
    /// those, so it leaves one out only together with all that it builds on in the group.
    async fn landed_before(&self, group: &[Commit]) -> ApiResult<HashMap<CommitId, Commit>> {
        let inside: HashSet<&CommitId> = group.iter().map(Commit::id).collect();
        let mut found = HashMap::new();
        for commit in group {
            let mut parents = commit.parent_ids().iter();
            if parents.any(|parent| inside.contains(parent) && !found.contains_key(parent)) {
                continue;
            }
            let mut landed = self.recorded(commit).await?;
            if landed.is_none() {
                let same = merges::landed(self.repo, self.base, commit).await;
                landed = same.map_err(backend_err)?;
            }
            if let Some(before) = landed {
                found.insert(commit.id().clone(), before);
            }
        }
        Ok(found)
    }
}

/// Writes a rewritten commit without the signature of the commit it replaces, signed by
/// `signer` if there is one.
async fn write(
    builder: CommitBuilder<'_>,
    signer: Option<&Arc<ServerSigner>>,
) -> ApiResult<Commit> {
    let _signing = signer.and_then(job::sign_with);
    builder
        .set_sign_behavior(SignBehavior::Drop)
        .write()
        .await
        .map_err(backend_err)
}

/// Squashes a group (`commits`, parents first) into one commit on `onto`; `None` when the group
/// is one commit already on `onto` that keeps its description. `signer` signs the result.
async fn squash(
    mut_repo: &mut MutableRepo,
    commits: &[Commit],
    onto: &CommitId,
    message: Option<&str>,
    committer: &Signature,
    signer: Option<&Arc<ServerSigner>>,
) -> ApiResult<Option<Commit>> {
    let (Some(first), Some(tip)) = (commits.first(), commits.last()) else {
        return Err(ApiError::internal("a merge group without commits"));
    };
    if commits.len() == 1
        && first.parent_ids() == std::slice::from_ref(onto)
        && message.is_none_or(|message| message == first.description())
    {
        return Ok(None);
    }
    let store = mut_repo.store().clone();
    let inside: HashSet<&CommitId> = commits.iter().map(Commit::id).collect();
    let mut outside: Vec<CommitId> = Vec::new();
    for commit in commits {
        for parent in commit.parent_ids() {
            if !inside.contains(parent) && !outside.contains(parent) {
                outside.push(parent.clone());
            }
        }
    }
    let mut outside_commits = Vec::with_capacity(outside.len());
    for id in &outside {
        outside_commits.push(store.get_commit_async(id).await.map_err(backend_err)?);
    }
    let base_tree = merges::merge_commit_trees(mut_repo, &outside_commits)
        .await
        .map_err(backend_err)?;
    let target = store.get_commit_async(onto).await.map_err(backend_err)?;
    let tree = merges::merge_terms(
        mut_repo,
        [
            (
                target.tree(),
                format!("{} (merge target)", target.conflict_label()),
            ),
            (base_tree, "parents of the merge group".to_owned()),
            (
                tip.tree(),
                format!("{} (merge group)", tip.conflict_label()),
            ),
        ],
    )
    .await
    .map_err(backend_err)?;
    let description = match message {
        Some(message) => message.to_owned(),
        None => default_message(commits),
    };
    let builder = mut_repo
        .new_commit(vec![onto.clone()], tree)
        .set_description(description)
        .set_author(first.author().clone())
        .set_committer(committer.clone());
    Ok(Some(write(builder, signer).await?))
}

/// The description of a squashed group: a single change's own, else the titles of its changes,
/// one per line.
fn default_message(commits: &[Commit]) -> String {
    if let [commit] = commits {
        return commit.description().to_owned();
    }
    let titles: Vec<&str> = commits
        .iter()
        .filter_map(|commit| commit.description().lines().next())
        .filter(|title| !title.trim().is_empty())
        .collect();
    if titles.is_empty() {
        return String::new();
    }
    let mut message = titles.join("\n");
    message.push('\n');
    message
}

/// How a merge's publish went.
enum Published {
    /// The operation published as `seq`.
    Done(u64),
    /// The target bookmark moved since the plan (the intent is cleared): plan again.
    TargetMoved,
    /// The source ref moved since the plan (the intent is cleared): `stale_state`.
    SourceMoved,
}

/// Steps 3 and 4: [`publish`], then [`finalize`] what it published. After an error the operation
/// may be in the log all the same. If [`recover`] finds it there and finishes the merge, that
/// counts as [`Published::Done`].
async fn publish_and_finalize(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    plan: &Plan,
) -> ApiResult<Published> {
    let outcome = async {
        let published = publish(state, project, project_id, plan).await?;
        if let Published::Done(seq) = published {
            finalize(state, &plan.proposal_id, &plan.pending, seq).await?;
        }
        Ok(published)
    }
    .await;
    let err = match outcome {
        Ok(published) => return Ok(published),
        Err(err) => err,
    };
    let number = plan.number;
    match recover(state, project, project_id).await {
        Ok(finished) => {
            if let Some((_, seq)) = finished.into_iter().find(|(id, _)| *id == plan.proposal_id) {
                tracing::warn!(project = %project.key, number, seq, "recovered a merge from: {err}");
                return Ok(Published::Done(seq));
            }
        }
        Err(recovery) => tracing::warn!(
            project = %project.key,
            number,
            "cannot settle the intent of a failed merge yet: {recovery}"
        ),
    }
    Err(err)
}

/// The description of the operation that merges proposal `#number`.
fn description(number: i32) -> String {
    format!("merge proposal #{number}")
}

/// Stores the intent, publishes the plan's operation, and records it (step 3). A rejection
/// clears the intent. An error keeps it, since the operation may have published before the error.
async fn publish(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    plan: &Plan,
) -> ApiResult<Published> {
    let packs = if plan.pack.is_empty() {
        Vec::new()
    } else {
        let pack_id = ingest_pack(project, plan.pack.clone(), &[]).await?.pack_id;
        if pack_id.is_empty() {
            Vec::new()
        } else {
            vec![pack_id]
        }
    };
    server_signing::record(&state.db, project_id, &plan.pending.actor, &plan.signed).await?;
    set_pending(state, &plan.proposal_id, Some(plan.pending.to_json()?)).await?;
    #[cfg(test)]
    hooks::run(&hooks::BEFORE_PUBLISH, project.key.as_str()).await;
    let response = push::publish(
        project,
        push::Publish {
            packs,
            pack: Bytes::new(),
            updates: plan.updates.clone(),
            pins: plan.pins.clone(),
            description: description(plan.number),
            client: SERVER_CLIENT.to_owned(),
            context: &plan.context,
            authority: Authority::Server,
        },
    )
    .await?;
    #[cfg(test)]
    hooks::run(&hooks::AFTER_PUBLISH, project.key.as_str())
        .await
        .transpose()?;
    if !response.accepted {
        set_pending(state, &plan.proposal_id, None).await?;
        let stale = |kind: pb::RefKind, name: &str| {
            response.results.iter().any(|result| {
                result.outcome() == Outcome::Stale && result.kind() == kind && result.name == name
            })
        };
        if stale(plan.pending.source_kind(), &plan.pending.source_ref) {
            tracing::info!(project = %project.key, number = plan.number, "merge went stale: the proposal moved");
            return Ok(Published::SourceMoved);
        }
        if stale(pb::RefKind::Bookmark, &plan.pending.to_bookmark) {
            tracing::info!(project = %project.key, number = plan.number, "merge went stale; retrying");
            return Ok(Published::TargetMoved);
        }
        return Err(service::rejection(&response));
    }
    let seq = response.op_seq;
    let mut pending = plan.pending.clone();
    pending.op_seq = Some(seq);
    set_pending(state, &plan.proposal_id, Some(pending.to_json()?)).await?;
    service::advance_projects_row(state, project).await;
    Ok(Published::Done(seq))
}

async fn set_pending(
    state: &AppState,
    proposal_id: &ProposalId,
    pending: Option<serde_json::Value>,
) -> ApiResult<()> {
    proposal::ActiveModel {
        id: Unchanged(proposal_id.clone()),
        pending_merge: Set(pending),
        ..Default::default()
    }
    .update(&state.db)
    .await?;
    Ok(())
}

/// Records a published merge in one transaction (step 4 of the module documentation) and clears
/// the intent.
pub(super) async fn finalize(
    state: &AppState,
    proposal_id: &ProposalId,
    pending: &PendingMerge,
    seq: u64,
) -> ApiResult<()> {
    let now = Utc::now();
    let op_seq = saturating_i64(seq);
    let actor = Some(pending.actor.clone());
    let txn = projects::write_txn(state).await?;
    for (index, group) in pending.groups.iter().enumerate() {
        proposal_merge_group::Entity::update_many()
            .col_expr(
                proposal_merge_group::Column::State,
                Expr::value(ProposalGroupState::Merged),
            )
            .col_expr(
                proposal_merge_group::Column::MergeOrder,
                Expr::value(group.merge_order),
            )
            .col_expr(
                proposal_merge_group::Column::MergeStrategy,
                Expr::value(pending.strategy),
            )
            .col_expr(
                proposal_merge_group::Column::MergedById,
                Expr::value(pending.actor.clone()),
            )
            .col_expr(
                proposal_merge_group::Column::MergedOpSeq,
                Expr::value(op_seq),
            )
            .col_expr(
                proposal_merge_group::Column::MergedBaseCommitId,
                Expr::value(group.base_commit_id.clone()),
            )
            .col_expr(
                proposal_merge_group::Column::MergedHeadCommitId,
                Expr::value(group.head_commit_id.clone()),
            )
            .col_expr(
                proposal_merge_group::Column::MergedChangeIds,
                Expr::value(json!(group.change_ids)),
            )
            .col_expr(proposal_merge_group::Column::MergedAt, Expr::value(now))
            .col_expr(proposal_merge_group::Column::UpdatedAt, Expr::value(now))
            .filter(proposal_merge_group::Column::Id.eq(group.group_id.clone()))
            .exec(&txn)
            .await?;
        // Other stacks can have the old commits of the rest too, which lands from the new ones.
        let last = index + 1 == pending.groups.len();
        let rest = (pending.remaining.iter())
            .chain(&pending.left_out)
            .filter(|_| last);
        let rewritten = (group.commits.iter())
            .chain(rest)
            .filter(|commit| commit.old_commit_id != commit.new_commit_id)
            .map(|commit| proposal_landed_commit::ActiveModel {
                commit_id: Set(commit.old_commit_id.clone()),
                group_id: Set(group.group_id.clone()),
                landed_commit_id: Set(commit.new_commit_id.clone()),
            })
            .collect::<Vec<_>>();
        if !rewritten.is_empty() {
            proposal_landed_commit::Entity::insert_many(rewritten)
                .on_conflict_do_nothing()
                .exec(&txn)
                .await?;
        }
        let payload = json!({
            "group_id": group.group_id,
            "merge_order": group.merge_order,
            "strategy": pending.strategy.as_str(),
            "op_seq": seq,
            "to_bookmark": pending.to_bookmark,
            "base_commit_id": group.base_commit_id,
            "head_commit_id": group.head_commit_id,
            "change_ids": group.change_ids,
            "fast_forward": group.fast_forward,
            "final": pending.final_merge,
            "rebased": pending.remaining.len(),
            "conflicted": pending
                .remaining
                .iter()
                .filter(|commit| commit.conflicted)
                .map(|commit| commit.change_id.as_str())
                .collect::<Vec<_>>(),
        });
        rows::event(
            &txn,
            proposal_id,
            actor.clone(),
            ProposalEventKind::GroupMerged,
            payload,
        )
        .await?;
    }

    let reviews: Vec<_> = proposal_review::Entity::find()
        .filter(proposal_review::Column::ProposalId.eq(proposal_id.clone()))
        .all(&txn)
        .await?
        .into_iter()
        .map(|review| review.id)
        .collect();
    if !reviews.is_empty() {
        for commit in pending
            .remaining
            .iter()
            .filter(|commit| !commit.conflicted && commit.old_commit_id != commit.new_commit_id)
        {
            proposal_review_commit::Entity::update_many()
                .col_expr(
                    proposal_review_commit::Column::CommitId,
                    Expr::value(commit.new_commit_id.clone()),
                )
                .filter(proposal_review_commit::Column::ReviewId.is_in(reviews.clone()))
                .filter(proposal_review_commit::Column::ChangeId.eq(commit.change_id.clone()))
                .filter(proposal_review_commit::Column::CommitId.eq(commit.old_commit_id.clone()))
                .exec(&txn)
                .await?;
            proposal_approval::Entity::update_many()
                .col_expr(
                    proposal_approval::Column::CommitId,
                    Expr::value(commit.new_commit_id.clone()),
                )
                .filter(proposal_approval::Column::ProposalId.eq(proposal_id.clone()))
                .filter(proposal_approval::Column::ChangeId.eq(commit.change_id.clone()))
                .filter(proposal_approval::Column::CommitId.eq(commit.old_commit_id.clone()))
                .exec(&txn)
                .await?;
        }
    }

    let found = proposal::Entity::find_by_id(proposal_id.clone())
        .one(&txn)
        .await?
        .ok_or_else(|| ApiError::internal("a merged proposal disappeared"))?;
    let mut edit = proposal::ActiveModel {
        id: Unchanged(proposal_id.clone()),
        pending_merge: Set(None),
        updated_at: Set(now),
        ..Default::default()
    };
    if pending.final_merge {
        edit.state = Set(ProposalState::Merged);
        edit.merged_at = Set(Some(now));
        edit.closed_at = Set(None);
        edit.last_op_seq = Set(Some(op_seq));
        rows::event(
            &txn,
            proposal_id,
            actor.clone(),
            ProposalEventKind::StateChanged,
            json!({
                "from": found.state.as_str(),
                "to": ProposalState::Merged.as_str(),
                "op_seq": seq,
            }),
        )
        .await?;
        if pending.close_issues {
            let issues: Vec<_> = proposal_issue::Entity::find()
                .filter(proposal_issue::Column::ProposalId.eq(proposal_id.clone()))
                .all(&txn)
                .await?
                .into_iter()
                .map(|link| link.issue_id)
                .collect();
            if !issues.is_empty() {
                issue::Entity::update_many()
                    .col_expr(issue::Column::State, Expr::value(IssueState::Closed))
                    .col_expr(issue::Column::UpdatedAt, Expr::value(now))
                    .filter(issue::Column::Id.is_in(issues))
                    .filter(issue::Column::State.eq(IssueState::Open))
                    .exec(&txn)
                    .await?;
            }
        }
    }
    edit.update(&txn).await?;
    pins::request(&txn, proposal_id).await?;
    txn.commit().await?;
    // The updates write to other projects, so they wait until this one's lock is released.
    pins::wake();
    links::touch_linked(state, proposal_id).await;
    Ok(())
}

/// Finishes or drops the intents that crashed or failed merges of the project left, whatever
/// state their proposal is in now (see the module documentation). Gives the proposals whose merge
/// it finished, each with the operation that landed it. The caller holds the project's
/// [`indexer::lock`].
pub(super) async fn recover(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
) -> ApiResult<Vec<(ProposalId, u64)>> {
    let mut finished = Vec::new();
    let pending = rows::pending(&state.db, project_id).await?;
    if pending.is_empty() {
        return Ok(finished);
    }
    project.refresh().await?;
    let current = project.current_op();
    for row in &pending {
        let proposal = &row.proposal;
        let json = proposal.pending_merge.clone().unwrap_or_default();
        let intent: PendingMerge = match serde_json::from_value(json) {
            Ok(intent) => intent,
            Err(err) => {
                tracing::warn!(
                    project = %project.key,
                    number = row.number,
                    "dropping an unreadable merge intent: {err}"
                );
                set_pending(state, &proposal.id, None).await?;
                continue;
            }
        };
        let mut published = intent.op_seq;
        if published.is_none() {
            for seq in intent.base_seq.saturating_add(1)..=current.seq {
                let op = if seq == current.seq {
                    Some(current.as_ref().clone())
                } else {
                    project.read_op(seq).await?
                };
                if op.is_some_and(|op| intent.matches(&op, row.number)) {
                    published = Some(seq);
                    break;
                }
            }
        }
        match published {
            Some(seq) => {
                tracing::info!(
                    project = %project.key,
                    number = row.number,
                    seq,
                    "finishing an interrupted merge"
                );
                finalize(state, &proposal.id, &intent, seq).await?;
                state.live.touch(project.key.as_str()).await;
                finished.push((proposal.id.clone(), seq));
            }
            None => {
                tracing::info!(
                    project = %project.key,
                    number = row.number,
                    "dropping a merge intent that never published"
                );
                set_pending(state, &proposal.id, None).await?;
            }
        }
    }
    Ok(finished)
}
