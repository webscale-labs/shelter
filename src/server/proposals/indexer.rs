//! The proposal operation-log indexer (G5): derives `proposal_revisions` from the operation log,
//! since no transaction spans the log (in `Storage`) and the proposal rows (in SeaORM).
//!
//! [`index_project`] walks the operations after the project's cursor `projects.proposals_op_seq`
//! up to the current one, serialized per project by [`lock`]:
//!
//! - A change of `proposals["pr-N"]`, or of a bookmark that is the `source_ref` of a draft or
//!   open bookmark proposal, records a revision: the next version, the operation, the new head,
//!   the base (the `to_bookmark` target at that operation, else the previous revision's), the
//!   trigger, and the actor (the caller of the protocol push that wrote the
//!   operation, when the caller of [`index_project`] names it; else none). Operations older than
//!   the proposal are skipped, and a head equal to the latest revision's records nothing.
//! - An operation of a server merge ([`super::merge`]) records the merged proposal's revision as
//!   `group_merged`; the merge finalizes before it indexes, so the operation is known by the
//!   `merged_op_seq` of the groups it landed. It records one also when it left the source ref
//!   alone but moved the base (a fast-forwarded partial merge). A final merge leaves the proposal
//!   merged, which the indexer doesn't follow otherwise: its operation records one last
//!   `group_merged` revision whose head and base are the target after the merge (an empty stack:
//!   every change landed), so the revisions end where the proposal did, whatever became of its
//!   source ref. A source bookmark it deleted closes nothing.
//! - A revision after the first reconciles the proposal's cut points against the previous
//!   revision's stack ([`stack::reconcile`]): each broken cut moves or is dropped, with a
//!   `cut_reconciled` event. What was in a draft group stays a draft in the group that takes it
//!   ([`rows::carried_drafts`]). A stack that cannot be loaded (pruned commits, too large) is logged
//!   and leaves the cuts alone.
//! - A deleted source bookmark closes its proposal (`state_changed` with reason
//!   `source_deleted`, `closed_at`, `last_op_seq`). A deleted `pr-N` is the server's own close or
//!   merge, which updates the rows itself.
//!
//! The rows of one operation and the cursor advance commit in one transaction, so a rerun after a
//! crash records nothing twice. After the walk, every draft or open proposal is caught up with the
//! current view: a source ref whose head has no revision yet records one at the current operation
//! (the first revision of a bookmark proposal, or a bookmark that moved while its proposal was
//! closed), a missing source bookmark closes the proposal, and so does a missing `pr-N` of an
//! anonymous proposal that has a revision and no merge in flight (reason `ref_deleted`: a close
//! whose rows never committed, or a reopen whose ref never published). A proposal the indexer
//! closes has its latest head and base pinned ([`service::pin_latest`]), and the projects of the
//! proposals linked with it have their live stamps touched ([`links::touch_linked`]). An anonymous
//! proposal without `pr-N` and without a revision is left from a create that stopped in between, so
//! it is deleted.
//!
//! A run that fails after an operation was published is tried again in the background until it works
//! ([`retry`]).
//!
//! When sandbox CI is configured, the same transaction also queues its jobs: a `trunk` job for
//! every operation that moved the default bookmark to a resolved commit (server merges included),
//! keyed by the operation and carrying the exact old and new commit IDs, and a `proposal` job for
//! every `opened` or `pushed` revision recorded, keyed by the proposal and its version (a head
//! that moves back still gets a fresh job). Rejected and unchanged pushes never appear in the
//! operation log, so they queue nothing, and `group_merged` revisions run no proposal check. This
//! walks projects without proposals too, so a trunk move is evaluated even when nobody opened a
//! proposal on the project. A wiki ([`is_wiki`]) queues no jobs.
//!
//! The default bookmark is the one that the operation names, which its push was checked against,
//! never today's: another one may have become trunk since, and a job of a commit that didn't have
//! to follow the rules of trunk would be saved, signed, and published. The same goes for the deploy
//! bookmarks and `deploy` jobs.
//!
//! [`reconcile`] runs at startup: it deletes the `pr-N` refs no proposal owns, then indexes each
//! project.
//!
//! Every run first finishes or drops the merge intents (`proposals.pending_merge`) that a crash
//! left behind ([`merge::recover`]), so a merge's operation never indexes as a plain push.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::Utc;
use jj_lib::backend::ChangeId;
use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ActiveValue::Unchanged, ColumnTrait, ConnectionTrait,
    DatabaseTransaction, DbErr, EntityTrait, QueryFilter,
};
use serde_json::json;
use shelter_proto::pb;

use super::links;
use super::merge;
use super::rows;
use super::rows::Row;
use super::service;
use super::stack;
use super::stack::Stack;
use crate::AppState;
use crate::server::ci;
use crate::server::ci_effects;
use crate::server::ci_runners;
use crate::server::db::write_txn;
use crate::server::entities::{project, proposal, proposal_merge_group, proposal_revision};
use crate::server::enums::{
    ProposalEventKind, ProposalGroupState, ProposalRevisionTrigger, ProposalSourceKind,
    ProposalState,
};
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_ecosystem;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::repo::snapshot::Snapshot;
use crate::server::site_previews;
use crate::server::storage::ProjectPath;
use crate::server::subprojects::is_wiki;
use crate::server::typeid::{ProjectId, ProposalId, ProposalRevisionId, UserId};

type Locks = parking_lot::Mutex<HashMap<ProjectId, Arc<tokio::sync::Mutex<()>>>>;

static LOCKS: LazyLock<Locks> = LazyLock::new(Locks::default);

/// Serializes the indexer and the proposal writes of one project within this process.
pub async fn lock(project_id: &ProjectId) -> tokio::sync::OwnedMutexGuard<()> {
    let mutex = LOCKS.lock().entry(project_id.clone()).or_default().clone();
    mutex.lock_owned().await
}

/// The user who wrote the operation `op_seq`, who becomes the actor of the revisions it records.
#[derive(Clone, Debug)]
pub struct Actor {
    pub op_seq: u64,
    pub user: UserId,
    /// They moved the refs of the operation themselves, with a push or an edit, and so vouch for the
    /// commits ([`site_previews::note_pushes`]). Not for a merge, which rebases the rest of a proposal, nor for
    /// what this server wrote in their name.
    pub by_hand: bool,
}

/// Indexes the operations of `project` after its cursor (see the module documentation).
/// `actor`: the operation a protocol push just wrote and its caller. Call it after every
/// accepted publish.
pub async fn index_project(
    state: &AppState,
    project: &Arc<Project>,
    actor: Option<Actor>,
) -> ApiResult<()> {
    let project_id = rows::project_id(project);
    let _guard = lock(&project_id).await;
    if let Err(err) = index_locked(state, project, &project_id, actor.as_ref()).await {
        retry(state, &project_id, actor.as_ref());
        return Err(err);
    }
    state.live.touch(project.key.as_str()).await;
    Ok(())
}

/// How long [`retry`] waits before each try. The last one repeats.
const RETRIES: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
];

/// The projects that [`retry`] is busy with.
static RETRYING: LazyLock<parking_lot::Mutex<HashSet<ProjectId>>> = LazyLock::new(Default::default);

/// Indexes a project in the background until that works, after a run failed whose operation is
/// published: nobody else may come to index it, and its jobs and revisions would be missing.
/// `actor` is that of the failed run.
pub(super) fn retry(state: &AppState, project_id: &ProjectId, actor: Option<&Actor>) {
    if !RETRYING.lock().insert(project_id.clone()) {
        return;
    }
    let (state, project_id, actor) = (state.clone(), project_id.clone(), actor.cloned());
    tokio::spawn(async move {
        let mut waits = RETRIES.iter();
        let mut wait = RETRIES[0];
        loop {
            wait = waits.next().copied().unwrap_or(wait);
            tokio::time::sleep(wait).await;
            match index_again(&state, &project_id, actor.as_ref()).await {
                Ok(()) => break,
                Err(err) => tracing::warn!(project = %project_id, "indexing failed again: {err}"),
            }
        }
        RETRYING.lock().remove(&project_id);
    });
}

/// One try of [`retry`]. A project that is gone needs no index.
async fn index_again(
    state: &AppState,
    project_id: &ProjectId,
    actor: Option<&Actor>,
) -> ApiResult<()> {
    let row = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await?;
    let Some(path) = row.and_then(|row| ProjectPath::parse(&row.path)) else {
        return Ok(());
    };
    let project = state.registry.get(&path).await?;
    if rows::project_id(&project) != *project_id {
        return Err(ApiError::conflict("stale_state", "the project was moved"));
    }
    let _guard = lock(project_id).await;
    index_locked(state, &project, project_id, actor).await?;
    state.live.touch(path.as_str()).await;
    Ok(())
}

/// [`index_project`] as if this server ran jobs itself (`local`), so that a test can cover what is
/// queued without a Playpen runner.
#[cfg(test)]
pub(crate) async fn index_project_with_automation(
    state: &AppState,
    project: &Arc<Project>,
    actor: Option<Actor>,
    local: bool,
) -> ApiResult<()> {
    let project_id = rows::project_id(project);
    let _guard = lock(&project_id).await;
    index_locked_with(state, project, &project_id, actor.as_ref(), local).await?;
    state.live.touch(project.key.as_str()).await;
    Ok(())
}

/// [`index_project`] for a caller that holds the project's [`lock`].
pub(super) async fn index_locked(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    actor: Option<&Actor>,
) -> ApiResult<()> {
    index_locked_with(state, project, project_id, actor, state.ci.is_some()).await
}

/// Whether operations of the project at `path` queue jobs: this server (`local`) or a remote runner
/// takes them, and the project is no wiki.
async fn runs_jobs(
    state: &AppState,
    path: &str,
    project_id: &ProjectId,
    local: bool,
) -> Result<bool, DbErr> {
    Ok(!is_wiki(path) && (local || ci_runners::has_runner(&state.db, project_id).await?))
}

async fn index_locked_with(
    state: &AppState,
    project: &Project,
    project_id: &ProjectId,
    actor: Option<&Actor>,
    local: bool,
) -> ApiResult<()> {
    let automation = runs_jobs(state, project.key.as_str(), project_id, local).await?;
    project.refresh().await?;
    merge::recover(state, project, project_id).await?;
    let current = project.current_op();
    // First, so that no check of the commits ends before. Whatever indexed the operation already.
    if let Some(actor) = actor.filter(|actor| actor.by_hand)
        && state.hosting.is_some()
        && !is_wiki(project.key.as_str())
    {
        let op = match actor.op_seq == current.seq {
            true => Some(current.clone()),
            false => project.read_op(actor.op_seq).await?.map(Arc::new),
        };
        if let Some(op) = op {
            site_previews::note_pushes(&state.db, project_id, &op, &actor.user).await?;
        }
    }
    let Some(row) = project::Entity::find_by_id(project_id.clone())
        .one(&state.db)
        .await?
    else {
        return Ok(());
    };
    let cursor = u64::try_from(row.proposals_op_seq).unwrap_or(0);
    let active = rows::active(&state.db, project_id).await?;
    let mut finished = rows::merged_after(&state.db, project_id, row.proposals_op_seq).await?;

    let mut run = Run {
        state,
        project,
        project_id,
        actor,
        automation,
        local,
        active,
        latest: HashMap::new(),
        snapshot: None,
        merges: HashMap::new(),
    };
    for seq in cursor.saturating_add(1)..=current.seq {
        // Without jobs to queue, a project with no proposal has nothing to index.
        if !run.automation && run.active.is_empty() && finished.is_empty() {
            break;
        }
        let op = if seq == current.seq {
            current.clone()
        } else {
            match project.read_op(seq).await? {
                Some(op) => Arc::new(op),
                None => {
                    tracing::warn!(project = %project.key, seq, "operation missing; not indexed");
                    continue;
                }
            }
        };
        let view = op.view.clone().unwrap_or_default();
        let mut steps = Vec::new();
        for change in &op.changes {
            steps.extend(run.plan_change(&op, &view, change).await?);
        }
        // A merge that left the source ref alone still records the revision of its new base.
        let active = std::mem::take(&mut run.active);
        for row in &active {
            let planned = |step: &Step| step.row.proposal.id == row.proposal.id;
            if steps.iter().any(planned) || !run.merged_at(&row.proposal.id, seq).await? {
                continue;
            }
            let source = &row.proposal.source_ref;
            if let Some(target) = rows::view_target(&view, rows::source_kind(&row.proposal), source)
            {
                steps.extend(run.plan_revision(row, seq, &view, target).await?);
            }
        }
        run.active = active;
        // A final merge records the proposal's last revision at its operation.
        let seq_i64 = saturating_i64(seq);
        for row in finished.extract_if(.., |row| row.proposal.last_op_seq == Some(seq_i64)) {
            steps.extend(run.plan_final(row, seq, &view).await?);
        }
        // Each move of trunk or a deploy bookmark queues jobs, which need its exact commits.
        let moves = run.automation
            && (op.changes.iter()).any(|change| change.kind() == pb::RefKind::Bookmark);
        if !steps.is_empty() || moves {
            run.write(seq, steps, moves.then_some(&*op)).await?;
        }
    }
    let view = current.view.clone().unwrap_or_default();
    let mut steps = Vec::new();
    let active = std::mem::take(&mut run.active);
    for row in &active {
        steps.extend(run.plan_current(row, current.seq, &view).await?);
    }
    run.active = active;
    if !steps.is_empty() || cursor < current.seq {
        run.write(current.seq, steps, None).await?;
    }
    // The rows only tell others which projects use theirs, so a failure doesn't fail the push.
    if let Err(err) =
        nix_ecosystem::follow_trunk(state, project_id, &view, &row.default_bookmark).await
    {
        tracing::warn!(project = %project.key, "cannot index flake dependents: {err:#}");
    }
    Ok(())
}

/// The head and base of a proposal's latest revision.
#[derive(Clone, Debug)]
struct Latest {
    version: i32,
    op_seq: u64,
    head: String,
    base: String,
}

impl From<proposal_revision::Model> for Latest {
    fn from(revision: proposal_revision::Model) -> Self {
        Self {
            version: revision.version,
            op_seq: u64::try_from(revision.op_seq).unwrap_or(0),
            head: revision.head_commit_id,
            base: revision.base_commit_id,
        }
    }
}

impl Latest {
    /// The revision after `previous`.
    fn after(previous: Option<&Self>, op_seq: u64, head: String, base: String) -> Self {
        Self {
            version: previous.map_or(1, |latest| latest.version + 1),
            op_seq,
            head,
            base,
        }
    }

    fn is_at(&self, head: &str, base: &str) -> bool {
        self.head == head && self.base == base
    }
}

/// A cut that broke, and where [`stack::reconcile`] moved it (`None`: dropped).
struct CutFix {
    group: proposal_merge_group::Model,
    new: Option<String>,
}

/// What a new revision does to the merge groups of its proposal.
#[derive(Default)]
struct CutFixes {
    cuts: Vec<CutFix>,
    /// Which groups are drafts then ([`rows::carried_drafts`]).
    drafts: Vec<(Option<ChangeId>, ProposalGroupState)>,
}

/// What one operation changes of a proposal.
struct Step {
    row: Row,
    change: Change,
}

enum Change {
    /// It has a new latest revision.
    Record {
        latest: Latest,
        trigger: ProposalRevisionTrigger,
        cuts: CutFixes,
    },
    /// It closes: its source bookmark was deleted (`source_deleted`), or the `pr-N` of an open
    /// anonymous proposal is gone (`ref_deleted`: a close or reopen that crashed).
    Close { reason: &'static str },
    /// Its create stopped before it published `pr-N`.
    Delete,
}

/// The default bookmark's move in an operation, as exact commit IDs.
struct TrunkMove {
    before: Option<String>,
    after: String,
}

/// One run of the indexer over a project.
struct Run<'a> {
    state: &'a AppState,
    project: &'a Project,
    project_id: &'a ProjectId,
    actor: Option<&'a Actor>,
    /// Whether the run queues sandbox-CI jobs for the operations it walks: this server or a remote
    /// runner takes them, and the project is no wiki.
    automation: bool,
    /// Whether this server runs jobs itself.
    local: bool,
    /// The draft and open proposals, updated as the run closes them.
    active: Vec<Row>,
    /// Latest revisions, loaded on first use and updated as the run records them.
    latest: HashMap<ProposalId, Option<Latest>>,
    /// The current snapshot, opened on first use: stacks of past revisions are read by commit ID,
    /// as hidden commits.
    snapshot: Option<Snapshot>,
    /// The operations that merged groups of each proposal, loaded on first use.
    merges: HashMap<ProposalId, HashSet<u64>>,
}

impl Run<'_> {
    /// Whether operation `seq` merged groups of the proposal.
    async fn merged_at(&mut self, proposal_id: &ProposalId, seq: u64) -> ApiResult<bool> {
        if !self.merges.contains_key(proposal_id) {
            let ops = rows::groups(&self.state.db, proposal_id)
                .await?
                .into_iter()
                .filter_map(|group| u64::try_from(group.merged_op_seq?).ok())
                .collect();
            self.merges.insert(proposal_id.clone(), ops);
        }
        Ok(self.merges[proposal_id].contains(&seq))
    }

    /// The step of a change in operation `op`, if it is a proposal's source ref.
    async fn plan_change(
        &mut self,
        op: &pb::StoredOperation,
        view: &pb::View,
        change: &pb::RefChange,
    ) -> ApiResult<Option<Step>> {
        let Some(row) = self.active.iter().find(|row| {
            rows::source_kind(&row.proposal) == change.kind()
                && row.proposal.source_ref == change.name
        }) else {
            return Ok(None);
        };
        if op.timestamp_millis < row.proposal.created_at.timestamp_millis() {
            return Ok(None);
        }
        let row = row.clone();
        match &change.new_target {
            None if change.kind() == pb::RefKind::Bookmark => {
                let reason = "source_deleted";
                let change = Change::Close { reason };
                Ok(Some(Step { row, change }))
            }
            // A deleted `pr-N` is the server's own close or merge; a crashed one is caught up
            // by `plan_current`.
            None => Ok(None),
            Some(target) => self.plan_revision(&row, op.seq, view, target).await,
        }
    }

    /// The step that catches a proposal up with the current view at operation `seq`: a new head
    /// records a revision; a missing source bookmark closes the proposal, and so does a missing
    /// `pr-N` of an anonymous proposal that has a revision and no merge in flight (a close
    /// whose rows never committed, or a reopen whose ref never published).
    async fn plan_current(
        &mut self,
        row: &Row,
        seq: u64,
        view: &pb::View,
    ) -> ApiResult<Option<Step>> {
        let proposal = &row.proposal;
        if let Some(target) =
            rows::view_target(view, rows::source_kind(proposal), &proposal.source_ref)
        {
            return self.plan_revision(row, seq, view, target).await;
        }
        let change = if proposal.source_kind == ProposalSourceKind::Bookmark {
            Change::Close {
                reason: "source_deleted",
            }
        } else if proposal.pending_merge.is_some() {
            return Ok(None);
        } else if self.latest(&proposal.id).await?.is_some() {
            Change::Close {
                reason: "ref_deleted",
            }
        } else {
            tracing::info!(
                project = %self.project.key,
                number = row.number,
                "deleting a proposal whose create never published its ref"
            );
            Change::Delete
        };
        let row = row.clone();
        Ok(Some(Step { row, change }))
    }

    /// The revision of the proposal `row` whose source ref is at `target` in operation `seq`, if its
    /// head is new, or the operation merged groups of it and moved its base.
    async fn plan_revision(
        &mut self,
        row: &Row,
        seq: u64,
        view: &pb::View,
        target: &pb::RefTarget,
    ) -> ApiResult<Option<Step>> {
        let proposal = &row.proposal;
        let Some(head) = target.as_normal() else {
            tracing::warn!(
                project = %self.project.key,
                seq,
                source = proposal.source_ref,
                "the source ref of a proposal is conflicted; no revision recorded"
            );
            return Ok(None);
        };
        let head = hex::encode(head);
        let previous = self.latest(&proposal.id).await?;
        // Whatever came before the latest revision is recorded already.
        if previous.as_ref().is_some_and(|latest| seq < latest.op_seq) {
            return Ok(None);
        }
        let merged = self.merged_at(&proposal.id, seq).await?;
        if !merged && previous.as_ref().is_some_and(|latest| latest.head == head) {
            return Ok(None);
        }
        let base = rows::ref_commit(view, pb::RefKind::Bookmark, &proposal.to_bookmark)
            .map(|base| base.hex())
            .or_else(|| previous.as_ref().map(|latest| latest.base.clone()));
        let Some(base) = base else {
            tracing::warn!(
                project = %self.project.key,
                seq,
                target = proposal.to_bookmark,
                "the target bookmark of a proposal is missing; no first revision recorded"
            );
            return Ok(None);
        };
        if (previous.as_ref()).is_some_and(|latest| latest.is_at(&head, &base)) {
            return Ok(None);
        }
        let latest = Latest::after(previous.as_ref(), seq, head, base);
        let cuts = match &previous {
            Some(previous) => self.reconcile_cuts(proposal, previous, &latest).await?,
            None => CutFixes::default(),
        };
        // An operation of a server merge lands groups and rebases the rest of the stack at once.
        let trigger = if previous.is_none() {
            ProposalRevisionTrigger::Opened
        } else if merged {
            ProposalRevisionTrigger::GroupMerged
        } else {
            ProposalRevisionTrigger::Pushed
        };
        let change = Change::Record {
            latest,
            trigger,
            cuts,
        };
        let row = row.clone();
        Ok(Some(Step { row, change }))
    }

    /// The last revision of the proposal `row`, which operation `seq` merged for good: its head and
    /// base are the target bookmark after the merge. Its cuts belong to frozen groups and stay.
    async fn plan_final(&mut self, row: Row, seq: u64, view: &pb::View) -> ApiResult<Option<Step>> {
        let bookmark = &row.proposal.to_bookmark;
        let Some(target) = rows::ref_commit(view, pb::RefKind::Bookmark, bookmark) else {
            tracing::warn!(
                project = %self.project.key,
                seq,
                target = bookmark,
                "the target bookmark of a merged proposal is missing; no last revision recorded"
            );
            return Ok(None);
        };
        let target = target.hex();
        let previous = self.latest(&row.proposal.id).await?;
        if (previous.as_ref()).is_some_and(|latest| latest.is_at(&target, &target)) {
            return Ok(None);
        }
        let change = Change::Record {
            latest: Latest::after(previous.as_ref(), seq, target.clone(), target),
            trigger: ProposalRevisionTrigger::GroupMerged,
            cuts: CutFixes::default(),
        };
        Ok(Some(Step { row, change }))
    }

    async fn latest(&mut self, proposal_id: &ProposalId) -> ApiResult<Option<Latest>> {
        if let Some(latest) = self.latest.get(proposal_id) {
            return Ok(latest.clone());
        }
        let latest = rows::latest_revision(&self.state.db, proposal_id)
            .await?
            .map(Latest::from);
        self.latest.insert(proposal_id.clone(), latest.clone());
        Ok(latest)
    }

    /// The cuts of `proposal` that break from the `previous` revision's stack to the `current`
    /// one, and where they go, with the groups that are drafts then.
    async fn reconcile_cuts(
        &mut self,
        proposal: &proposal::Model,
        previous: &Latest,
        current: &Latest,
    ) -> ApiResult<CutFixes> {
        let groups = rows::groups(&self.state.db, &proposal.id).await?;
        let ids = rows::cut_ids(&groups);
        if ids.is_empty() {
            return Ok(CutFixes::default());
        }
        let Some(before) = self.stack(&previous.base, &previous.head).await else {
            return Ok(CutFixes::default());
        };
        let Some(after) = self.stack(&current.base, &current.head).await else {
            return Ok(CutFixes::default());
        };
        let decisions = stack::reconcile(&before, &after, &ids);
        let mut now: Vec<ChangeId> = (ids.iter())
            .filter(|id| !decisions.iter().any(|decision| decision.old == **id))
            .cloned()
            .collect();
        now.extend(decisions.iter().filter_map(|decision| decision.new.clone()));
        let drafts = rows::carried_drafts(&groups, &before, &after, &now);
        let cuts = (decisions.into_iter())
            .filter_map(|decision| {
                let old = decision.old.reverse_hex();
                let group = rows::cut_rows(&groups)
                    .find(|group| group.boundary_change_id.as_deref() == Some(&old))?;
                Some(CutFix {
                    group: group.clone(),
                    new: decision.new.map(|id| id.reverse_hex()),
                })
            })
            .collect();
        Ok(CutFixes { cuts, drafts })
    }

    /// Clears the test results of the commits of a proposal that end none of its groups since its
    /// revision `latest`: the Checks tab shows only those tips. A check that is still running then
    /// may store its results after this; they stay until the next revision.
    async fn clear_reports(
        &mut self,
        proposal_id: &ProposalId,
        latest: &Latest,
    ) -> Result<(), DbErr> {
        let db = &self.state.db;
        let mut old = ci::reported_commits(db, proposal_id).await?;
        old.retain(|commit| *commit != latest.head);
        if old.is_empty() {
            return Ok(());
        }
        let groups = rows::groups(db, proposal_id).await?;
        let mut tips: Vec<String> = groups
            .iter()
            .filter_map(|group| group.merged_head_commit_id.clone())
            .collect();
        let cuts = rows::cut_ids(&groups);
        if !cuts.is_empty() {
            let Some(stack) = self.stack(&latest.base, &latest.head).await else {
                return Ok(());
            };
            tips.extend(
                cuts.iter()
                    .filter_map(|change| stack.commit_of(change))
                    .map(|commit| commit.hex()),
            );
        }
        old.retain(|commit| !tips.contains(commit));
        ci::clear_reports(db, proposal_id, &old).await
    }

    /// The stack `base..head` (hex commit IDs), or `None` (logged) when it cannot be loaded.
    async fn stack(&mut self, base: &str, head: &str) -> Option<Stack> {
        let (Some(base_id), Some(head_id)) =
            (CommitId::try_from_hex(base), CommitId::try_from_hex(head))
        else {
            tracing::warn!(project = %self.project.key, base, head, "bad commit ID in a revision");
            return None;
        };
        if self.snapshot.is_none() {
            match self.state.registry.snapshot(&self.project.key).await {
                Ok(snapshot) => self.snapshot = Some(snapshot),
                Err(err) => {
                    tracing::warn!(project = %self.project.key, "cannot open a snapshot: {err}");
                    return None;
                }
            }
        }
        match stack::load(self.snapshot.as_ref()?, &base_id, &head_id).await {
            Ok(stack) => Some(stack),
            Err(err) => {
                tracing::warn!(
                    project = %self.project.key,
                    base,
                    head,
                    "cannot load a proposal stack; cuts not reconciled: {err}"
                );
                None
            }
        }
    }

    /// Writes `steps` of operation `seq`, queues the sandbox jobs of the revisions that run checks
    /// and of the bookmarks that `moves` (that operation) moved, and moves the cursor to `seq`, all
    /// in one transaction.
    async fn write(
        &mut self,
        seq: u64,
        steps: Vec<Step>,
        moves: Option<&pb::StoredOperation>,
    ) -> ApiResult<()> {
        let project_id = self.project_id;
        let txn = write_txn(&self.state.db).await?;
        let mut queued_any = false;
        for step in &steps {
            queued_any |= self.write_step(&txn, seq, step).await?;
        }
        if let Some(op) = moves {
            if let Some(trunk) = trunk_move(op) {
                let before = trunk.before.as_deref();
                let (bookmark, after) = (&op.default_bookmark, &trunk.after);
                ci::queue_trunk(&txn, project_id, seq, bookmark, before, after, self.local).await?;
                queued_any = true;
            }
            queued_any |=
                ci_effects::queue_deploy_builds(&txn, project_id, seq, op, self.local).await?;
        }
        advance_cursor(&txn, project_id, saturating_i64(seq)).await?;
        txn.commit().await?;
        if queued_any {
            self.state.runner_hub.notify_jobs();
        }
        for Step { row, change } in steps {
            let id = row.proposal.id;
            match change {
                Change::Record { latest, .. } => {
                    if let Err(err) = self.clear_reports(&id, &latest).await {
                        tracing::warn!(project = %self.project.key, "cannot clear old check reports: {err}");
                    }
                    self.latest.insert(id, Some(latest));
                }
                Change::Close { .. } => {
                    self.active.retain(|row| row.proposal.id != id);
                    links::touch_linked(self.state, &id).await;
                    // A closed proposal's recorded history stays readable (D4), even when its
                    // target moves on without it.
                    service::pin_latest(self.state, self.project, &id, row.number).await;
                }
                Change::Delete => self.active.retain(|row| row.proposal.id != id),
            }
        }
        Ok(())
    }

    /// Writes the rows of `step`; gives whether it queued a job.
    async fn write_step(
        &self,
        txn: &DatabaseTransaction,
        seq: u64,
        step: &Step,
    ) -> ApiResult<bool> {
        let now = Utc::now();
        let actor = self
            .actor
            .filter(|actor| actor.op_seq == seq)
            .map(|actor| actor.user.clone());
        let proposal = &step.row.proposal;
        match &step.change {
            Change::Record {
                latest,
                trigger,
                cuts,
            } => {
                // A `group_merged` revision runs no proposal check. The version keys a head that
                // returns to an earlier commit as a fresh check.
                let check = self.automation && *trigger != ProposalRevisionTrigger::GroupMerged;
                if check {
                    ci::queue_proposal(
                        txn,
                        self.project_id,
                        &proposal.id,
                        step.row.number,
                        &latest.head,
                        &latest.base,
                        latest.version,
                        self.local,
                    )
                    .await?;
                }
                proposal_revision::ActiveModel {
                    id: Set(ProposalRevisionId::new()),
                    proposal_id: Set(proposal.id.clone()),
                    version: Set(latest.version),
                    op_seq: Set(saturating_i64(seq)),
                    head_commit_id: Set(latest.head.clone()),
                    base_commit_id: Set(latest.base.clone()),
                    trigger: Set(*trigger),
                    actor_id: Set(actor.clone()),
                    created_at: Set(now),
                }
                .insert(txn)
                .await?;
                for fix in &cuts.cuts {
                    if let Some(new) = &fix.new {
                        proposal_merge_group::ActiveModel {
                            id: Unchanged(fix.group.id.clone()),
                            boundary_change_id: Set(Some(new.clone())),
                            ..Default::default()
                        }
                        .update(txn)
                        .await?;
                    } else {
                        proposal_merge_group::Entity::delete_by_id(fix.group.id.clone())
                            .exec(txn)
                            .await?;
                    }
                    let payload = json!({
                        "from": fix.group.boundary_change_id,
                        "to": fix.new,
                        "version": latest.version,
                    });
                    let kind = ProposalEventKind::CutReconciled;
                    rows::event(txn, &proposal.id, actor.clone(), kind, payload).await?;
                }
                rows::set_drafts(txn, &proposal.id, &cuts.drafts).await?;
                rows::touch(txn, &proposal.id, now).await?;
                return Ok(check);
            }
            Change::Close { reason } => {
                proposal::ActiveModel {
                    id: Unchanged(proposal.id.clone()),
                    state: Set(ProposalState::Closed),
                    closed_at: Set(Some(now)),
                    last_op_seq: Set(Some(saturating_i64(seq))),
                    updated_at: Set(now),
                    ..Default::default()
                }
                .update(txn)
                .await?;
                let payload = json!({
                    "from": proposal.state.as_str(),
                    "to": ProposalState::Closed.as_str(),
                    "reason": reason,
                    "op_seq": seq,
                });
                let kind = ProposalEventKind::StateChanged;
                rows::event(txn, &proposal.id, actor, kind, payload).await?;
            }
            Change::Delete => rows::delete(txn, proposal).await?,
        }
        Ok(false)
    }
}

/// The default bookmark's move in `op`, as its exact old and new commit IDs, when the operation
/// changed the bookmark to a resolved commit. A deletion, an unresolved target, or a change of
/// another ref yields `None`, so only a real move is queued.
fn trunk_move(op: &pb::StoredOperation) -> Option<TrunkMove> {
    let change = op.changes.iter().find(|change| {
        change.kind() == pb::RefKind::Bookmark && change.name == op.default_bookmark
    })?;
    let after = hex::encode(change.new_target.as_ref()?.as_normal()?);
    let before = change
        .old_target
        .as_ref()
        .and_then(pb::RefTarget::as_normal)
        .map(hex::encode);
    if before.as_deref() == Some(after.as_str()) {
        return None;
    }
    Some(TrunkMove { before, after })
}

/// Moves the cursor of a project forward to `seq`, never backwards.
async fn advance_cursor<C: ConnectionTrait>(
    db: &C,
    project_id: &ProjectId,
    seq: i64,
) -> Result<(), DbErr> {
    project::Entity::update_many()
        .col_expr(project::Column::ProposalsOpSeq, Expr::value(seq))
        .filter(project::Column::Id.eq(project_id.clone()))
        .filter(project::Column::ProposalsOpSeq.lt(seq))
        .exec(db)
        .await?;
    Ok(())
}

/// Startup reconciliation, per project (a project that fails is logged and skipped):
///
/// - deletes the `pr-N` refs that no draft or open proposal (or merge in flight) owns: the
///   orphans of creates whose rows were deleted after their ref published;
/// - indexes the project, which also finishes merge intents.
///
/// A project with no draft or open proposal, no merge intent, no proposal merged after its
/// cursor, and no orphan `pr-N` only has its cursor moved to its `op_seq`.
pub async fn reconcile(state: &AppState) -> anyhow::Result<()> {
    for row in project::Entity::find().all(&state.db).await? {
        let Some(path) = ProjectPath::parse(&row.path) else {
            tracing::warn!(
                project = row.path,
                "bad project path; proposals not indexed"
            );
            continue;
        };
        if let Err(err) = reconcile_project(state, &path, &row).await {
            tracing::warn!(project = row.path, "proposal indexing failed: {err}");
            retry(state, &row.id, None);
        }
    }
    Ok(())
}

/// The source refs of the proposals of a project that may own a `pr-N`: draft or open ones, and
/// ones with a merge in flight.
fn owned_refs(active: &[Row], pending: &[Row]) -> HashSet<String> {
    active
        .iter()
        .chain(pending)
        .filter(|row| row.proposal.source_kind == ProposalSourceKind::Anonymous)
        .map(|row| row.proposal.source_ref.clone())
        .collect()
}

/// The `pr-N` refs of `view` that no proposal among `owned` owns.
fn orphans<'a>(view: &'a pb::View, owned: &HashSet<String>) -> Vec<&'a pb::Ref> {
    view.proposals
        .iter()
        .filter(|found| !owned.contains(&found.name))
        .collect()
}

async fn reconcile_project(
    state: &AppState,
    path: &ProjectPath,
    row: &project::Model,
) -> ApiResult<()> {
    let project_id = &row.id;
    let active = rows::active(&state.db, project_id).await?;
    let pending = rows::pending(&state.db, project_id).await?;
    let finished = rows::merged_after(&state.db, project_id, row.proposals_op_seq).await?;
    // The stored view, without loading the project.
    let stored = state
        .registry
        .storage()
        .latest_op(row.id.storage_id())
        .await?;
    let stored_view = stored.and_then(|op| op.view).unwrap_or_default();
    let owned = owned_refs(&active, &pending);
    let unowned = !orphans(&stored_view, &owned).is_empty();
    // With sandbox CI, here or on a remote runner, a backlog may hold trunk moves (a crash after
    // publishing, before indexing), so walk it even when no proposal needs catching up.
    let backlog = row.op_seq > row.proposals_op_seq
        && runs_jobs(state, path.as_str(), project_id, state.ci.is_some()).await?;
    if active.is_empty() && pending.is_empty() && finished.is_empty() && !unowned && !backlog {
        return Ok(advance_cursor(&state.db, project_id, row.op_seq).await?);
    }
    let project = state.registry.get(path).await?;
    let _guard = lock(project_id).await;
    project.refresh().await?;
    let view = project.current_view();
    let orphaned = orphans(&view, &owned);
    if !orphaned.is_empty() {
        let names: Vec<&str> = orphaned.iter().map(|found| found.name.as_str()).collect();
        tracing::info!(project = %path, refs = ?names, "deleting proposal refs no proposal owns");
        let kind = pb::RefKind::Proposal;
        let updates = orphaned
            .into_iter()
            .map(|found| rows::ref_update(kind, &found.name, found.target.clone(), None))
            .collect();
        let description = "delete orphaned proposal refs".to_owned();
        service::publish_server(state, &project, updates, Vec::new(), description).await?;
    }
    index_locked(state, &project, project_id, None).await?;
    state.live.touch(path.as_str()).await;
    Ok(())
}
