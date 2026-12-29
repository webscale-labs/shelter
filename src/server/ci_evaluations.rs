//! What the pages of a project show of the evaluations of its flake, and what they start.

use std::collections::HashSet;

use jj_lib::backend::CommitId;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use treat::extract::Extract;

use super::ci::CheckStatus;
use super::ci_graph::BuildGraph;
use super::ci_shelter_pins::{OutputAudience, require_ci_output};
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::built_closures::{
    self, BuiltClosure, Closures, OutputKey, stored_manifest_json,
};
use crate::server::ci_automation::{
    DEV_SHELLS, PACKAGES, evaluation_key, local_system, queue_evaluation, queue_trunk,
};
use crate::server::ci_cache::MAX_EXPORT_ERROR_BYTES;
use crate::server::ci_cve::{ProposalCves, proposal_cves};
use crate::server::ci_manifest::{
    Change, EvalStats, EvalStatus, FlakeChange, FlakeOutput, Manifest, compare,
    compute_nixos_diffs, decode_stored_manifest,
};
use crate::server::db::write_txn;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::lock_diff::{self, LockFileDiff};
use crate::server::nix_diff::{
    ClosureDiff, ClosureSnapshot, ClosureSnapshotView, OutputClosureDiff, parse_narinfo_references,
};
use crate::server::nix_drv_diff::{ChangedInput, Changes};
use crate::server::nix_nixos_diff::NixosHostDiff;
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::query::{exists, scalar, statement};
use crate::server::reads::{self, FlakeFile, project_path};
use crate::server::repo::files::{EntryKind, PathRead};
use crate::server::repo::snapshot::Snapshot;
use crate::server::storage::ProjectPath;
use crate::server::subprojects::is_wiki;
use crate::server::text::tail;
use crate::server::typeid::{ProjectId, UserId};

#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug)]
pub enum EvaluationStatus {
    Disabled,
    Queued,
    Running,
    Passed,
    Failed,
    TimedOut,
    Error,
}

impl From<CheckStatus> for EvaluationStatus {
    fn from(value: CheckStatus) -> Self {
        match value {
            CheckStatus::Queued => Self::Queued,
            CheckStatus::Running => Self::Running,
            CheckStatus::Passed => Self::Passed,
            CheckStatus::Failed => Self::Failed,
            CheckStatus::TimedOut => Self::TimedOut,
            CheckStatus::Error => Self::Error,
        }
    }
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct SystemRunStatus {
    pub job_id: i64,
    pub system: String,
    pub status: EvaluationStatus,
    pub runner_name: Option<String>,
}

#[treat::schema]
pub struct FlakeEvaluation {
    pub status: EvaluationStatus,
    pub eval_status: EvalStatus,
    pub description: Option<String>,
    pub outputs: Vec<FlakeOutput>,
    /// Null for on-demand evaluation or if the old tree could not be evaluated.
    pub changes: Option<Vec<FlakeChange>>,
    pub log: Option<String>,
    pub graph: Option<BuildGraph>,
    /// Per-system execution status and runner attribution for this commit.
    pub system_runs: Vec<SystemRunStatus>,
    /// Only the status is there, as the rest can show inputs that the viewer can't read. `log` says so.
    pub output_hidden: bool,
    /// The viewer may start the checks again, as this is trunk ([`run_trunk_checks`]).
    pub can_run_checks: bool,
    /// The jobs that were to add the rest of the packages to the binary cache, and came to nothing.
    pub cache_failures: Vec<CacheJobFailure>,
}

/// A job that added nothing to the binary cache.
#[treat::schema]
pub struct CacheJobFailure {
    pub system: String,
    pub log: String,
}

impl FlakeEvaluation {
    fn empty(status: EvaluationStatus, log: Option<String>) -> Self {
        Self {
            status,
            eval_status: EvalStatus::Complete,
            log,
            description: None,
            outputs: Vec::new(),
            changes: None,
            graph: None,
            system_runs: Vec::new(),
            output_hidden: false,
            can_run_checks: false,
            cache_failures: Vec::new(),
        }
    }
}

#[derive(FromQueryResult)]
struct StoredEvaluation {
    status: CheckStatus,
    before_commit: Option<String>,
    manifest: Option<String>,
    changes: Option<String>,
    log: Option<String>,
    build_graph: Option<String>,
}

/// The exact revision a Flake page shows.
struct Revision {
    path: ProjectPath,
    project_id: ProjectId,
    commit: String,
    id: CommitId,
}

impl Revision {
    async fn resolve(state: &AppState, path: &str, commit: String) -> ApiResult<Self> {
        let path = project_path(path)?;
        let project = state.registry.get(&path).await?;
        let project_id = project_id(&project);
        let invalid = || ApiError::bad_request("bad_commit_id", "Invalid flake evaluation commit");
        if commit.len() != 2 * project.id_len() || commit.bytes().any(|c| c.is_ascii_uppercase()) {
            return Err(invalid());
        }
        let id = CommitId::try_from_hex(&commit).ok_or_else(invalid)?;
        Ok(Self {
            path,
            project_id,
            commit,
            id,
        })
    }

    /// Why `viewer` may not see what jobs for `commit` of the project gave.
    async fn refusal(
        &self,
        state: &AppState,
        viewer: &UserId,
        commit: &str,
    ) -> ApiResult<Option<String>> {
        OutputAudience::of(state, &self.project_id, commit)
            .await?
            .refusal(&state.db, Some(viewer))
            .await
    }

    /// The recorded evaluation as `viewer` may see it: at least its status.
    async fn recorded(
        &self,
        state: &AppState,
        viewer: &UserId,
    ) -> ApiResult<Option<FlakeEvaluation>> {
        // The build of a system whose last runner is gone says less than any other.
        let sql = format!(
            "SELECT status, before_commit, manifest, changes, log, build_graph FROM sandbox_jobs j
             WHERE project_id = ? AND commit_id = ?
             AND (kind = 'trunk' OR (kind = 'eval' AND (job_key = ? OR status = 'passed')))
             ORDER BY CASE kind WHEN 'trunk' THEN 0 ELSE 1 END, {}, id DESC LIMIT 1",
            super::ci_runners::abandoned(state.ci.is_some())
        );
        let Some(row) = StoredEvaluation::find_by_statement(statement(
            sql,
            [
                self.project_id.as_str().into(),
                self.commit.as_str().into(),
                evaluation_key(&self.commit).into(),
            ],
        ))
        .one(&state.db)
        .await?
        else {
            return Ok(None);
        };
        if row.status == CheckStatus::Queued
            && let Some(why) = no_active_runner(state, &self.project_id).await?
        {
            return Ok(Some(FlakeEvaluation::empty(
                EvaluationStatus::Disabled,
                Some(why),
            )));
        }
        let system_runs = self.system_runs(state).await?;
        if let Some(refusal) = self.refusal(state, viewer, &self.commit).await? {
            return Ok(Some(FlakeEvaluation {
                system_runs,
                output_hidden: true,
                ..FlakeEvaluation::empty(row.status.into(), Some(refusal))
            }));
        }
        // The changes and the log also show the revision before.
        let before_refusal = match &row.before_commit {
            Some(before) => self.refusal(state, viewer, before).await?,
            None => None,
        };
        let invalid = |error| {
            ApiError::internal(format!(
                "could not read the saved flake evaluation: {error}"
            ))
        };
        let mut manifest: Manifest = row
            .manifest
            .as_deref()
            .map(decode_stored_manifest)
            .transpose()
            .map_err(invalid)?
            .unwrap_or_default();
        let mut changes: Option<Vec<FlakeChange>> = row
            .changes
            .as_deref()
            .filter(|_| before_refusal.is_none())
            .map(serde_json::from_str)
            .transpose()
            .map_err(invalid)?;
        let project = state.registry.get(&self.path).await?;
        // An older commit may have built what this one changed or what it changed from, such as
        // when a push takes a change back.
        let modified: HashSet<OutputKey> = changes
            .iter()
            .flatten()
            .filter(|change| change.kind == PACKAGES && change.change == Change::Modified)
            .filter_map(|change| Some((change.system.clone()?, change.name.clone())))
            .collect();
        let closures = async |commit: &str, evaluated: Option<built_closures::Derivations>| {
            let wanted = evaluated.map(|mut derivations| {
                derivations.retain(|key, _| modified.contains(key));
                derivations
            });
            built_closures::closures(&state.db, &project, commit, wanted.as_ref()).await
        };
        let evaluated = built_closures::derivations_of(&manifest.outputs);
        let new_closures = closures(&self.commit, Some(evaluated)).await?;
        let derivations = manifest
            .outputs
            .iter()
            .filter_map(|o| o.derivation.as_deref());
        let storage = &project.storage;
        let cache_errors = storage
            .export_errors(project.id, &derivations.collect())
            .await?;
        let builds = storage.read_all_builds(project.id, &self.commit).await?;
        for output in &mut manifest.outputs {
            if output.kind != PACKAGES && output.kind != DEV_SHELLS {
                continue;
            }
            let derivation = output.derivation.as_ref();
            output.cache_error = derivation.and_then(|drv| cache_errors.get(drv).cloned());
            let Some(system) = output.system.as_deref() else {
                continue;
            };
            if let Some(build) = builds
                .iter()
                .find(|b| b.kind == output.kind && b.attr == output.name && b.system == system)
            {
                output.cached_store_path = Some(build.store_path.clone());
                output.cached_nar_size = Some(build.nar_size);
            }
            let key = built_closures::key(&output.kind, system.to_owned(), &output.name);
            if let Some(built) = key.and_then(|key| new_closures.get(&key))
                && let Ok(closure) = ClosureSnapshot::parse(&built.json)
            {
                output.closure_size = Some(closure.total_size());
                output.closure_paths = Some(closure.closure.len() as i64);
            }
        }
        if let (Some(before), Some(changes)) = (row.before_commit.as_deref(), changes.as_mut())
            && !modified.is_empty()
        {
            let evaluated =
                built_closures::derivations(&state.db, self.project_id.as_str(), before).await?;
            add_closure_diffs(changes, &closures(before, evaluated).await?, &new_closures);
        }
        let graph = row
            .build_graph
            .as_deref()
            .and_then(|json| BuildGraph::parse(json).ok());
        Ok(Some(FlakeEvaluation {
            status: row.status.into(),
            eval_status: manifest.eval_status,
            description: manifest.description,
            outputs: manifest.outputs,
            changes,
            log: before_refusal.or(row.log),
            graph,
            system_runs,
            output_hidden: false,
            can_run_checks: false,
            cache_failures: self.cache_failures(state).await?,
        }))
    }

    /// What the last job for the binary cache said on each system, if that added nothing and no other follows.
    async fn cache_failures(&self, state: &AppState) -> Result<Vec<CacheJobFailure>, DbErr> {
        let rows = state
            .db
            .query_all_raw(statement(
                "SELECT target_system, coalesce(log, '') FROM sandbox_jobs j
                 WHERE project_id = ?1 AND kind = 'cache' AND commit_id = ?2 AND cache_failures > 0
                   AND status NOT IN ('queued', 'running')
                 ORDER BY target_system",
                [self.project_id.as_str().into(), self.commit.as_str().into()],
            ))
            .await?;
        rows.into_iter()
            .map(|row| {
                let log: String = row.try_get_by_index(1)?;
                Ok(CacheJobFailure {
                    system: row.try_get_by_index(0)?,
                    log: tail(&log, MAX_EXPORT_ERROR_BYTES).trim().to_owned(),
                })
            })
            .collect()
    }

    async fn system_runs(&self, state: &AppState) -> Result<Vec<SystemRunStatus>, DbErr> {
        #[derive(FromQueryResult)]
        struct SysRunRow {
            id: i64,
            target_system: String,
            status: CheckStatus,
            runner_name: Option<String>,
        }
        let sys_rows = SysRunRow::find_by_statement(statement(
            "SELECT j.id, j.target_system, j.status,
                    COALESCE(r.name, CASE WHEN j.runner_id IS NULL AND j.status != 'queued' AND j.attempt > 0 THEN 'local' ELSE NULL END) AS runner_name
             FROM sandbox_jobs j
             LEFT JOIN ci_runners r ON r.id = j.runner_id
             WHERE j.project_id = ? AND j.commit_id = ? AND j.kind IN ('trunk', 'eval')
             ORDER BY j.kind DESC, j.id DESC",
            [self.project_id.as_str().into(), self.commit.as_str().into()],
        ))
        .all(&state.db)
        .await?;
        let mut seen_systems = HashSet::new();
        let mut system_runs = Vec::new();
        for r in sys_rows {
            if seen_systems.insert(r.target_system.clone()) {
                system_runs.push(SystemRunStatus {
                    job_id: r.id,
                    system: r.target_system,
                    status: r.status.into(),
                    runner_name: r.runner_name,
                });
            }
        }
        system_runs.sort_by(|a, b| a.system.cmp(&b.system));
        Ok(system_runs)
    }
}

/// How the closure of the output `key` changed, if both are recorded.
fn closure_change(old: &Closures, new: &Closures, key: &OutputKey) -> Option<ClosureDiff> {
    let closure = |closures: &Closures| ClosureSnapshot::parse(&closures.get(key)?.json).ok();
    Some(ClosureDiff::between(&closure(old)?, &closure(new)?))
}

/// Adds how the closures of the modified packages among `changes` changed.
pub(super) fn add_closure_diffs(changes: &mut [FlakeChange], old: &Closures, new: &Closures) {
    for change in changes {
        if change.kind == PACKAGES
            && change.change == Change::Modified
            && let Some(system) = change.system.clone()
        {
            change.closure_diff = closure_change(old, new, &(system, change.name.clone()));
        }
    }
}

/// The closures of the outputs of `commit`, also of those that an older commit built.
async fn closures_at(state: &AppState, project: &Project, commit: &str) -> ApiResult<Closures> {
    let id = project_id(project);
    let evaluated = built_closures::derivations(&state.db, id.as_str(), commit).await?;
    built_closures::closures(&state.db, project, commit, evaluated.as_ref()).await
}

/// Closure diffs for every output whose closure at `from` and `to` is recorded, but for those that
/// both have from the same build.
pub async fn compare_closures(
    state: &AppState,
    viewer: &UserId,
    path: &ProjectPath,
    from: &str,
    to: &str,
) -> ApiResult<Vec<OutputClosureDiff>> {
    let snapshot = state.registry.snapshot(path).await?;
    let from_id = snapshot.resolve(from).await?;
    let to_id = snapshot.resolve(to).await?;
    let project = snapshot.project();
    let project_id = project_id(project);
    for commit in [&from_id, &to_id] {
        require_ci_output(state, Some(viewer), &project_id, &commit.hex()).await?;
    }
    let old_closures = closures_at(state, project, &from_id.hex()).await?;
    let new_closures = closures_at(state, project, &to_id.hex()).await?;
    let same_build = |key, new: &BuiltClosure| {
        let old = old_closures.get(key);
        old.is_some_and(|old| old.commit == new.commit)
    };
    let changed = new_closures
        .iter()
        .filter(|(key, new)| !same_build(key, new));
    let diffs = changed.filter_map(|(key, _)| {
        let diff = closure_change(&old_closures, &new_closures, key)?;
        let (system, attr) = key.clone();
        Some(OutputClosureDiff { attr, system, diff })
    });
    Ok(diffs.collect())
}

/// Closure diff for a single `(system, attr)` package between two exact commits.
#[treat::rpc(browser)]
pub async fn closure_diff(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    from_commit: String,
    to_commit: String,
    attr: String,
    system: String,
) -> ApiResult<Option<ClosureDiff>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = project_id(&project);
    for commit in [&from_commit, &to_commit] {
        require_ci_output(state, Some(&viewer.user().id), &project_id, commit).await?;
    }
    let old = closures_at(state, &project, &from_commit).await?;
    let new = closures_at(state, &project, &to_commit).await?;
    Ok(closure_change(&old, &new, &(system, attr)))
}

/// Full runtime closure breakdown for one cached package output at an exact commit.
#[treat::rpc(browser)]
pub async fn closure_snapshot(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
    attr: String,
    system: String,
) -> ApiResult<Option<ClosureSnapshotView>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = project_id(&project);
    require_ci_output(state, Some(&viewer.user().id), &project_id, &commit).await?;
    let Some(json) = project
        .storage
        .read_closure_snapshot(project.id, &commit, &system, &attr)
        .await?
    else {
        return Ok(None);
    };
    closure_view(&project, &json).await
}

/// The view of the closure `json`, or nothing if it can't be read. The guest leaves the references out of a
/// large closure, so those of the paths in the binary cache come from there.
pub(super) async fn closure_view(
    project: &Project,
    json: &str,
) -> ApiResult<Option<ClosureSnapshotView>> {
    let Ok(mut snapshot) = ClosureSnapshot::parse(json) else {
        return Ok(None);
    };
    let mut complete = true;
    if snapshot.closure.len() > 1
        && (snapshot.closure.iter()).all(|entry| entry.references.is_empty())
    {
        let hashes: Vec<&str> = (snapshot.closure.iter())
            .filter_map(|entry| Some(nix_store::parse(&entry.path)?.0))
            .collect();
        let narinfos = project.storage.read_narinfos(project.id, &hashes).await?;
        for entry in &mut snapshot.closure {
            let hash = nix_store::parse(&entry.path).map(|(hash, _)| hash);
            if let Some(narinfo) = hash.and_then(|hash| narinfos.get(hash)) {
                entry.references = parse_narinfo_references(narinfo);
            } else {
                complete = false;
            }
        }
    }
    Ok(Some(snapshot.to_view(complete)))
}

/// The evaluation cost of a proposal commit and of trunk, by the same guest image and for the same
/// system.
#[treat::schema]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EvalCost {
    pub before: EvalStats,
    pub after: EvalStats,
}

/// What evaluating `head` and `base` cost, if finished jobs recorded both under equal conditions.
async fn eval_cost(
    db: &DatabaseConnection,
    project: &str,
    base: &str,
    head: &str,
) -> Result<Option<EvalCost>, DbErr> {
    let Some(row) = db
        .query_one_raw(statement(
            "SELECT b.eval_stats, h.eval_stats FROM sandbox_jobs h
             JOIN sandbox_jobs b ON b.project_id = h.project_id
                 AND b.image_id = h.image_id AND b.target_system = h.target_system
             WHERE h.project_id = ?1 AND h.commit_id = ?3 AND b.commit_id = ?2
                 AND h.eval_stats IS NOT NULL AND b.eval_stats IS NOT NULL
                 AND h.status IN ('passed', 'failed', 'timed_out')
                 AND b.status IN ('passed', 'failed', 'timed_out')
             ORDER BY h.target_system = ?4 DESC, h.id DESC, b.id DESC LIMIT 1",
            [
                project.into(),
                base.into(),
                head.into(),
                local_system().into(),
            ],
        ))
        .await?
    else {
        return Ok(None);
    };
    let stats = |index| -> Result<Option<EvalStats>, DbErr> {
        let json: String = row.try_get_by_index(index)?;
        Ok(serde_json::from_str(&json).ok())
    };
    Ok(stats(0)?
        .zip(stats(1)?)
        .map(|(before, after)| EvalCost { before, after }))
}

/// Combined Nix impact of a proposal commit against the commit of the project's default bookmark
/// (`trunk()`) that it branched off: lockfile changes, evaluated output changes, evaluation cost, and runtime closure deltas.
#[treat::schema]
pub struct ProposalNixImpact {
    pub base_commit: Option<String>,
    pub head_commit: String,
    pub has_nix: bool,
    pub lock_diffs: Vec<LockFileDiff>,
    pub output_changes: Option<Vec<FlakeChange>>,
    pub head_eval_errors: i64,
    /// Null unless both revisions were evaluated completely and under equal conditions.
    pub eval_cost: Option<EvalCost>,
    /// The CVEs that each changed package adds and removes, without those that the repository's
    /// whitelist accepts.
    pub cve_diffs: Vec<crate::server::ci_cve::OutputCveDiff>,
    /// Whether every changed output that users run was scanned and compared with trunk's. False
    /// without a vulnerability database or closure data, and if CI doesn't build one of them, such as
    /// a host: no CVE in `cve_diffs` then proves nothing about it, and `cve_note` names it.
    pub cve_scanned: bool,
    /// Whether that holds for every changed package that CI builds, and it built at least one if
    /// there are outputs that it doesn't build. Lock updates may merge by themselves on this.
    pub cve_built_scanned: bool,
    /// Why the CVEs weren't scanned completely, or what is wrong with the whitelist.
    pub cve_note: Option<String>,
    /// Semantic NixOS system diffs (systemd units, firewall ports, `/etc`, packages, kernel).
    pub nixos_diffs: Vec<NixosHostDiff>,
    /// Whether an evaluation of the commit is queued or running, so asking again will show more.
    pub evaluating: bool,
    /// Why the viewer sees only the lock file changes: what the evaluations of the two commits gave
    /// can show inputs that the viewer can't read.
    pub output_hidden: Option<String>,
}

/// The commit of trunk that the impact of `commit` is measured against: the one that it branched off,
/// so that what landed on trunk since doesn't show up reversed. If there are several, the tip.
pub(super) async fn impact_base(snapshot: &Snapshot, commit: &CommitId) -> ApiResult<CommitId> {
    let trunk = snapshot.resolve("trunk()").await?;
    let range = vec![(trunk.clone(), commit.clone())];
    Ok(snapshot.combined_base(range).await?.unwrap_or(trunk))
}

/// Computes the Nix impact (lockfile diffs, evaluated output changes, and closure deltas) of
/// `commit` against the commit of `trunk()` that it branched off, without booting a VM.
#[treat::rpc(browser)]
pub async fn proposal_nix_impact(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<ProposalNixImpact> {
    proposal_nix_impact_inner(state, &viewer.user().id, &path, &commit).await
}

pub(crate) async fn proposal_nix_impact_inner(
    state: &AppState,
    user_id: &crate::server::typeid::UserId,
    path: &str,
    commit: &str,
) -> ApiResult<ProposalNixImpact> {
    let path = access::project_path(state, user_id, path).await?;
    let snapshot = state.registry.snapshot(&path).await?;
    let head_id = snapshot.resolve(commit).await?;
    let base_id = impact_base(&snapshot, &head_id).await.ok();
    let origin = &state.auth_runtime.origin;
    let (has_nix, lock_diffs) = lock_impact(&snapshot, base_id.as_ref(), &head_id, origin).await;
    let mut impact = ProposalNixImpact {
        base_commit: base_id.map(|id| id.hex()),
        head_commit: head_id.hex(),
        has_nix,
        lock_diffs,
        output_changes: None,
        nixos_diffs: Vec::new(),
        head_eval_errors: 0,
        eval_cost: None,
        cve_diffs: Vec::new(),
        cve_scanned: false,
        cve_built_scanned: false,
        cve_note: None,
        evaluating: false,
        output_hidden: None,
    };
    let (base, head) = (impact.base_commit.as_deref(), impact.head_commit.as_str());

    let project = snapshot.project();
    let project_id = project_id(project);
    for commit in std::iter::once(head).chain(base) {
        let audience = OutputAudience::of(state, &project_id, commit).await?;
        if let Some(refusal) = audience.refusal(&state.db, Some(user_id)).await? {
            impact.output_hidden = Some(refusal);
            return Ok(impact);
        }
    }
    let load_manifest = async |commit: &str| -> Option<Manifest> {
        let project = project_id.as_str();
        let json = stored_manifest_json(&state.db, project, commit, "'trunk', 'eval'").await;
        decode_stored_manifest(&json.ok()??).ok()
    };
    let after = load_manifest(head).await;
    let before = match base {
        Some(base) => load_manifest(base).await,
        None => None,
    };
    if let Some(after) = &after {
        let errors = after.outputs.iter().filter(|output| output.error.is_some());
        impact.head_eval_errors = saturating_i64(errors.count());
    }
    let mut cves = ProposalCves::default();
    if let (Some(base), Some(before), Some(after)) = (base, &before, &after) {
        impact.nixos_diffs = compute_nixos_diffs(before, after);
        let mut changes = compare(before, after);
        if changes.iter().any(|change| change.drv_diff.is_some()) {
            let differences = Changes {
                files: changed_files(state, &path, base, head).await,
                inputs: changed_inputs(&impact.lock_diffs),
            };
            for diff in changes
                .iter_mut()
                .filter_map(|change| change.drv_diff.as_mut())
            {
                diff.explain(&before.graph, &after.graph, &differences);
            }
        }
        let old_closures = closures_at(state, project, base).await?;
        let new_closures = closures_at(state, project, head).await?;
        add_closure_diffs(&mut changes, &old_closures, &new_closures);
        let local = state.ci.is_some();
        let systems = super::ci_runners::eligible_systems(&state.db, &project_id, local).await?;
        cves = proposal_cves(
            state,
            &snapshot,
            head,
            &changes,
            &systems,
            old_closures,
            new_closures,
        )
        .await?;
        impact.output_changes = Some(changes);
    } else if has_nix {
        cves.note = Some("trunk and this commit aren't both evaluated yet".to_owned());
    }
    impact.cve_diffs = cves.diffs;
    impact.cve_scanned = cves.scanned;
    impact.cve_built_scanned = cves.built_scanned;
    impact.cve_note = cves.note;
    if let Some(base) = base {
        impact.eval_cost = eval_cost(&state.db, project_id.as_str(), base, head).await?;
    }
    // Without a runner, a queued job stays queued: do not make the page wait for it.
    impact.evaluating = after.is_none()
        && exists(
            &state.db,
            "SELECT 1 FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'eval')
             AND status IN ('queued', 'running') LIMIT 1",
            [project_id.as_str().into(), head.into()],
        )
        .await?
        && no_active_runner(state, &project_id).await?.is_none();
    Ok(impact)
}

/// Whether the commits have anything for Nix, and what changed in their lock files.
async fn lock_impact(
    snapshot: &Snapshot,
    base: Option<&CommitId>,
    head: &CommitId,
    origin: &str,
) -> (bool, Vec<LockFileDiff>) {
    let read = async |id: Option<&CommitId>, name: &str| match id {
        Some(id) => reads::flake_file(snapshot, id, name)
            .await
            .unwrap_or_else(|err| FlakeFile::Unreadable(err.message)),
        None => FlakeFile::Missing,
    };
    let (flake_lock, tack_lock) = ("flake.lock", ".tack/pins.lock.json");
    let head_flake = read(Some(head), flake_lock).await;
    let head_tack = read(Some(head), tack_lock).await;
    let head_tack_toml = read(Some(head), ".tack/pins.toml").await;
    let base_flake = read(base, flake_lock).await;
    let base_tack = read(base, tack_lock).await;
    let files = [
        &head_flake,
        &head_tack,
        &head_tack_toml,
        &base_flake,
        &base_tack,
    ];
    let has_nix = files.iter().any(|file| **file != FlakeFile::Missing)
        || has_evaluable_nix(snapshot, head).await.unwrap_or(false);
    let mut diffs = Vec::new();
    if base_flake != head_flake {
        diffs.extend(lock_diff::diff_flake_lock(&base_flake, &head_flake, origin));
    }
    if base_tack != head_tack {
        let toml = head_tack_toml.text();
        diffs.extend(lock_diff::diff_tack_lock(
            &base_tack, &head_tack, toml, origin,
        ));
    }
    (has_nix, diffs)
}

/// The files that differ between two commits. Only a complete list says what else could be the cause of a
/// change, so `None` if there are too many.
async fn changed_files(
    state: &AppState,
    path: &ProjectPath,
    base: &str,
    head: &str,
) -> Option<Vec<String>> {
    let diff = reads::compare(state, path, base, head).await.ok()?;
    let complete = !diff.truncated
        && !diff.too_complex
        && usize::try_from(diff.changed) == Ok(diff.files.len());
    complete.then(|| diff.files.into_iter().map(|file| file.path).collect())
}

fn changed_inputs(diffs: &[LockFileDiff]) -> Vec<ChangedInput> {
    let entries = diffs.iter().flat_map(|diff| &diff.entries);
    let inputs = entries.map(|entry| {
        ChangedInput::new(
            &entry.name,
            entry.old_nar_hash.as_deref(),
            entry.new_nar_hash.as_deref(),
        )
    });
    inputs.collect()
}

#[treat::schema]
pub struct FlakeHistoryOutput {
    pub kind: String,
    pub system: Option<String>,
    pub name: String,
    pub ok: bool,
}

#[treat::schema]
pub struct FlakeHistoryClosure {
    pub attr: String,
    pub system: String,
    pub total_size: i64,
    pub path_count: i64,
}

#[treat::schema]
pub struct FlakeHistoryEntry {
    pub commit_id: String,
    pub status: EvaluationStatus,
    pub eval_status: EvalStatus,
    pub outputs: Vec<FlakeHistoryOutput>,
    pub closures: Vec<FlakeHistoryClosure>,
    /// The viewer may see only the status, as the outputs can show inputs that they can't read.
    pub output_hidden: bool,
}

/// Recent trunk evaluation & build history for a project (Hydra/Garnix-style matrix and closure
/// size trendline).
#[treat::rpc(browser)]
pub async fn flake_history(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    limit: Option<i64>,
) -> ApiResult<Vec<FlakeHistoryEntry>> {
    let path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&path).await?;
    let project_id = project_id(&project);
    let project_type_id = project_id.to_string();
    let limit = limit.unwrap_or(12).clamp(1, 20);

    #[derive(FromQueryResult)]
    struct HistoryRow {
        commit_id: String,
        status: CheckStatus,
        manifest: Option<String>,
        /// What CI built the commit for, also if its runner is gone by now.
        systems: String,
    }

    let rows = HistoryRow::find_by_statement(statement(
        "SELECT commit_id, status, manifest,
                (SELECT json_group_array(DISTINCT coalesce(built.target_system, ?1))
                 FROM sandbox_jobs built
                 WHERE built.project_id = job.project_id AND built.kind = 'trunk'
                     AND built.commit_id = job.commit_id) AS systems
         FROM sandbox_jobs job
         WHERE project_id = ?2 AND kind = 'trunk' AND status NOT IN ('queued', 'running')
         ORDER BY id DESC LIMIT ?3",
        [
            local_system().into(),
            project_type_id.as_str().into(),
            (limit * 2).into(),
        ],
    ))
    .all(&state.db)
    .await?;

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        if entries.len() >= usize::try_from(limit).unwrap_or(12) {
            break;
        }
        if !seen.insert(row.commit_id.clone()) {
            continue;
        }
        let audience = OutputAudience::of(state, &project_id, &row.commit_id).await?;
        let refusal = audience.refusal(&state.db, Some(&viewer.user().id)).await?;
        if refusal.is_some() {
            entries.push(FlakeHistoryEntry {
                commit_id: row.commit_id,
                status: row.status.into(),
                eval_status: EvalStatus::Complete,
                outputs: Vec::new(),
                closures: Vec::new(),
                output_hidden: true,
            });
            continue;
        }
        let manifest = row
            .manifest
            .as_deref()
            .and_then(|json| decode_stored_manifest(json).ok())
            .unwrap_or_default();
        let systems: Vec<String> =
            serde_json::from_str(&row.systems).map_err(ApiError::internal)?;
        let outputs = manifest
            .outputs
            .into_iter()
            .filter(|o| {
                o.system
                    .as_ref()
                    .is_none_or(|system| systems.contains(system))
            })
            .map(|o| FlakeHistoryOutput {
                kind: o.kind,
                system: o.system,
                name: o.name,
                ok: o.error.is_none(),
            })
            .collect();
        let snaps = project
            .storage
            .read_closure_snapshots(project.id, &row.commit_id)
            .await
            .unwrap_or_default();
        let mut closures: Vec<FlakeHistoryClosure> = snaps
            .into_iter()
            .filter_map(|((system, attr), json)| {
                let snap = ClosureSnapshot::parse(&json).ok()?;
                Some(FlakeHistoryClosure {
                    attr,
                    system,
                    total_size: snap.total_size(),
                    path_count: snap.closure.len() as i64,
                })
            })
            .collect();
        closures.sort_by(|a, b| a.attr.cmp(&b.attr).then_with(|| a.system.cmp(&b.system)));
        entries.push(FlakeHistoryEntry {
            commit_id: row.commit_id,
            status: row.status.into(),
            eval_status: manifest.eval_status,
            outputs,
            closures,
            output_hidden: false,
        });
    }
    Ok(entries)
}

/// The exact revision's recorded evaluation, if there is one.
#[treat::rpc(browser)]
pub async fn flake_evaluation(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<Option<FlakeEvaluation>> {
    let evaluation = flake_evaluation_inner(state, &viewer.user().id, &path, &commit).await?;
    let Some(mut evaluation) = evaluation else {
        return Ok(None);
    };
    evaluation.can_run_checks =
        can_run_trunk_checks(state, viewer.user(), &path, &commit, &evaluation).await?;
    Ok(Some(evaluation))
}

/// The jobs of a commit for the default bookmark.
struct TrunkRuns {
    /// The systems with a runner for the project on which no job of the commit waits or runs. A job
    /// that waits for the runner of another system doesn't hold these up.
    startable: Vec<String>,
    /// Whether any system has a runner.
    has_runner: bool,
    /// The last push of the commit and what trunk was before, if that queued a job.
    push: Option<(i64, Option<String>)>,
}

impl TrunkRuns {
    async fn of(
        db: &impl ConnectionTrait,
        project: &ProjectId,
        commit: &str,
        local: bool,
    ) -> Result<Self, DbErr> {
        #[derive(FromQueryResult)]
        struct Run {
            seq: i64,
            before_commit: Option<String>,
            target_system: String,
            pending: bool,
        }
        let mut systems = super::ci_runners::eligible_systems(db, project, local).await?;
        let has_runner = !systems.is_empty();
        let runs = Run::find_by_statement(statement(
            "SELECT CAST(job_key AS INTEGER) AS seq, before_commit, target_system,
                    status IN ('queued', 'running') AS pending
             FROM sandbox_jobs WHERE project_id = ?1 AND kind = 'trunk' AND commit_id = ?2
                 AND bookmark = (SELECT default_bookmark FROM projects WHERE id = ?1)
             ORDER BY seq DESC",
            [project.as_str().into(), commit.into()],
        ))
        .all(db)
        .await?;
        systems.retain(|system| {
            !runs
                .iter()
                .any(|run| run.pending && run.target_system == *system)
        });
        Ok(Self {
            startable: systems,
            has_runner,
            push: runs
                .into_iter()
                .next()
                .map(|run| (run.seq, run.before_commit)),
        })
    }
}

/// Why no evaluation of `project` starts now, if none does: nothing takes its jobs, or only a paused or
/// stopped runner.
async fn no_active_runner(state: &AppState, project: &ProjectId) -> Result<Option<String>, DbErr> {
    let local = state.ci.is_some();
    let ready = super::ci_runners::eligible_systems(&state.db, project, local).await?;
    if !ready.is_empty() {
        return Ok(None);
    }
    let why = super::ci_runners::missing_runner(&state.db, project, local).await?;
    Ok(Some(why.unwrap_or_else(|| {
        "Sandbox CI is not enabled on this server.".to_owned()
    })))
}

/// Whether `user` may start the checks of `commit` with [`run_trunk_checks`], which was evaluated to
/// `evaluation`.
async fn can_run_trunk_checks(
    state: &AppState,
    user: &user::Model,
    path: &str,
    commit: &str,
    evaluation: &FlakeEvaluation,
) -> ApiResult<bool> {
    if evaluation.output_hidden {
        return Ok(false);
    }
    let path = project_path(path)?;
    let project = state.registry.get(&path).await?;
    let project_id = project_id(&project);
    if is_wiki(path.as_str())
        || !crate::server::projects::can_maintain(&state.db, &project_id, user).await?
        || TrunkRuns::of(&state.db, &project_id, commit, state.ci.is_some())
            .await?
            .startable
            .is_empty()
    {
        return Ok(false);
    }
    let snapshot = state.registry.snapshot(&path).await?;
    Ok(snapshot
        .resolve("trunk()")
        .await
        .is_ok_and(|trunk| trunk.hex() == commit))
}

/// The code of a refusal to start checks of trunk that wait or run.
pub(crate) const CHECKS_RUN: &str = "ci_busy";

/// Runs the trunk job of `commit` again, for a maintainer, on every system that has a runner
/// and no such job already. `commit` has to be the tip of trunk still.
///
/// The job also adds the packages to the binary cache that it lacks, and tries those again that earlier
/// jobs failed to add. It is the job of the same push: effects that ran don't run again, and those that
/// waited for it, as it had failed, run once it passes.
#[treat::rpc(browser)]
pub async fn run_trunk_checks(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<()> {
    let user = viewer.user();
    let path = access::project_path(state, &user.id, &path).await?;
    if is_wiki(path.as_str()) {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "A wiki has no sandbox checks",
        ));
    }
    let project = state.registry.get(&path).await?;
    let project_id = project_id(&project);
    if !crate::server::projects::can_maintain(&state.db, &project_id, user).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run checks",
        ));
    }
    let snapshot = state.registry.snapshot(&path).await?;
    let trunk = snapshot.resolve("trunk()").await?;
    if trunk.hex() != commit {
        return Err(ApiError::conflict(
            "stale_state",
            "Trunk moved. Open its page and try again.",
        ));
    }
    require_ci_output(state, Some(&user.id), &project_id, &commit).await?;
    start_trunk_checks(state, &project, &commit, false).await?;
    tracing::info!(project = %path, commit, user = %user.id, "started the checks of trunk again");
    Ok(())
}

/// What [`run_trunk_checks`] does once the caller may do that and `commit` is known to be the tip of trunk.
/// Fails with [`CHECKS_RUN`] if there is nothing to start as all of them wait or run.
/// `new_site` says that production takes a new upload of its site even if that is unchanged.
pub(crate) async fn start_trunk_checks(
    state: &AppState,
    project: &Project,
    commit: &str,
    new_site: bool,
) -> ApiResult<()> {
    let project_id = project_id(project);
    let latest = project.storage.latest_seq(project.id).await?;
    let local = state.ci.is_some();
    project.storage.retry_exports(project.id).await?;
    // Two at once must not both find that nothing runs.
    let txn = write_txn(&state.db).await?;
    let runs = TrunkRuns::of(&txn, &project_id, commit, local).await?;
    if !runs.has_runner {
        return Err(ApiError::bad_request(
            "ci_disabled",
            "No active runner takes jobs of this project",
        ));
    }
    if runs.startable.is_empty() {
        return Err(ApiError::conflict(
            CHECKS_RUN,
            "The checks of trunk are queued or running already",
        ));
    }
    let bookmark = "SELECT default_bookmark FROM projects WHERE id = ?";
    let bookmark: Option<String> = scalar(&txn, bookmark, [project_id.as_str().into()]).await?;
    let bookmark = bookmark.ok_or_else(|| ApiError::project_not_found(&project.key))?;
    let sql = "SELECT max(CAST(job_key AS INTEGER)) FROM sandbox_jobs
                 WHERE project_id = ? AND kind = 'trunk' AND bookmark = ?";
    let newest = [project_id.as_str().into(), bookmark.as_str().into()];
    // Without a job, the maximum is NULL.
    let newest: Option<i64> = scalar(&txn, sql, newest).await?.flatten();
    // Trunk moved here while no runner took jobs, if it has no job, or if one of a later push has. Its effects
    // must then replace those of that push.
    let (seq, before) = runs
        .push
        .filter(|(seq, _)| newest.is_none_or(|newest| newest <= *seq))
        .unwrap_or_else(|| (saturating_i64(latest.unwrap_or(0)), None));
    txn.execute_raw(statement(
        "UPDATE sandbox_jobs
         SET status = 'queued', runner_id = NULL, lease_token_hash = NULL, lease_expires_at = NULL,
             finished_at = NULL, earlier_attempts = attempt, unconfirmed = 0
         WHERE project_id = ?1 AND kind = 'trunk' AND commit_id = ?2
           AND CAST(job_key AS INTEGER) = ?3
           AND target_system IN (SELECT value FROM json_each(?4))",
        [
            project_id.as_str().into(),
            commit.into(),
            seq.into(),
            serde_json::to_string(&runs.startable)
                .map_err(ApiError::internal)?
                .into(),
        ],
    ))
    .await?;
    // The systems that had no runner at the time of the push.
    let push = u64::try_from(seq).map_err(ApiError::internal)?;
    let before = before.as_deref();
    queue_trunk(&txn, &project_id, push, &bookmark, before, commit, local).await?;
    if new_site {
        let renew =
            "UPDATE site_environments SET renew = 1 WHERE project_id = ? AND proposal_id IS NULL";
        txn.execute_raw(statement(renew, [project_id.as_str().into()]))
            .await?;
    }
    txn.commit().await?;
    state.runner_hub.notify_jobs();
    Ok(())
}

pub(crate) async fn flake_evaluation_inner(
    state: &AppState,
    user_id: &crate::server::typeid::UserId,
    path: &str,
    commit: &str,
) -> ApiResult<Option<FlakeEvaluation>> {
    access::project_path(state, user_id, path).await?;
    Revision::resolve(state, path, commit.to_owned())
        .await?
        .recorded(state, user_id)
        .await
}

/// The exact revision's evaluation, queued on the first visit. It never queues a build, and
/// nothing for a wiki.
#[treat::rpc(browser)]
pub async fn evaluate_flake(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    commit: String,
) -> ApiResult<FlakeEvaluation> {
    let user = viewer.user();
    let viewer = &user.id;
    access::project_path(state, viewer, &path).await?;
    let revision = Revision::resolve(state, &path, commit).await?;
    if let Some(mut evaluation) = revision.recorded(state, viewer).await? {
        evaluation.can_run_checks =
            can_run_trunk_checks(state, user, &path, &revision.commit, &evaluation).await?;
        return Ok(evaluation);
    }
    if is_wiki(revision.path.as_str()) {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some("The flake of a wiki is not evaluated.".into()),
        ));
    }
    let project_id = revision.project_id.clone();
    if let Some(why) = no_active_runner(state, &project_id).await? {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Disabled,
            Some(why),
        ));
    }
    let snapshot = state.registry.snapshot(&revision.path).await?;
    if !has_evaluable_nix(&snapshot, &revision.id).await? {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some(
                "This revision has no regular flake.nix or Tack entrypoint (.tack/pins.toml with ci.nix or default.nix)."
                    .into(),
            ),
        ));
    }
    if let Some(refusal) = revision.refusal(state, viewer, &revision.commit).await? {
        return Ok(FlakeEvaluation {
            output_hidden: true,
            ..FlakeEvaluation::empty(EvaluationStatus::Error, Some(refusal))
        });
    }
    let queued = queue_evaluation(
        &state.db,
        &project_id,
        &revision.commit,
        None,
        state.ci.is_some(),
    )
    .await?;
    if queued {
        state.runner_hub.notify_jobs();
    }
    if !queued && revision.recorded(state, viewer).await?.is_none() {
        return Ok(FlakeEvaluation::empty(
            EvaluationStatus::Error,
            Some("The evaluation queue is full. Reload this page to try again.".into()),
        ));
    }
    Ok(FlakeEvaluation::empty(EvaluationStatus::Queued, None))
}

async fn has_regular_file(snapshot: &Snapshot, id: &CommitId, path: &str) -> ApiResult<bool> {
    let repo_path = RepoPathBuf::from_internal_string(path).expect("valid static repo path");
    Ok(matches!(
        snapshot.read_path(id, &repo_path, Some(1)).await?,
        PathRead::File(file) if file.kind == EntryKind::File
    ))
}

async fn has_evaluable_nix(snapshot: &Snapshot, id: &CommitId) -> ApiResult<bool> {
    if has_regular_file(snapshot, id, "flake.nix").await? {
        return Ok(true);
    }
    if has_regular_file(snapshot, id, ".tack/pins.toml").await?
        && (has_regular_file(snapshot, id, "ci.nix").await?
            || has_regular_file(snapshot, id, "default.nix").await?)
    {
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ci_automation::BUILD_SYSTEM;
    use crate::server::ci_automation::tests::database;
    use crate::server::{ci_automation, ci_runners};
    use crate::tests::execute;

    #[tokio::test]
    async fn costs_are_compared_only_under_equal_conditions() {
        let db = database().await;
        let schema = [ci_automation::SCHEMA, ci_runners::SCHEMA].concat();
        db.execute_unprepared(&schema.join(";")).await.unwrap();
        let stats = |count: i64| EvalStats {
            allocated_bytes: count,
            thunks: count,
            function_calls: count,
            duration_ms: None,
            peak_rss_bytes: None,
        };
        let insert = async |kind: &str,
                            commit: &str,
                            status: &str,
                            image: &str,
                            system: &str,
                            count| {
            let sql = "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, image_id, target_system, eval_stats)
                 VALUES ('one', ?1, ?2 || ?4 || ?5, ?2, ?3, ?4, ?5, ?6)";
            execute(
                &db,
                sql,
                [
                    kind.into(),
                    commit.into(),
                    status.into(),
                    image.into(),
                    system.into(),
                    serde_json::to_string(&stats(count)).unwrap().into(),
                ],
            )
            .await;
        };
        let arm = "aarch64-linux";
        insert("trunk", "base", "failed", "new", BUILD_SYSTEM, 10).await;
        insert("trunk", "base", "passed", "new", arm, 20).await;
        insert("eval", "same", "passed", "new", BUILD_SYSTEM, 11).await;
        insert("eval", "arm", "passed", "new", arm, 21).await;
        insert("eval", "old-image", "passed", "old", BUILD_SYSTEM, 12).await;
        insert("eval", "broken", "error", "new", BUILD_SYSTEM, 13).await;
        for (head, expected) in [
            ("same", Some((10, 11))),
            ("arm", Some((20, 21))),
            ("old-image", None),
            ("broken", None),
            ("missing", None),
        ] {
            let expected = expected.map(|(before, after)| EvalCost {
                before: stats(before),
                after: stats(after),
            });
            assert_eq!(
                eval_cost(&db, "one", "base", head).await.unwrap(),
                expected,
                "{head}"
            );
            assert_eq!(
                eval_cost(&db, "two", "base", head).await.unwrap(),
                None,
                "{head}"
            );
        }
    }
}
