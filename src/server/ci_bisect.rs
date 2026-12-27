//! Bisect: finds the first commit between a good and a bad revision that broke a check, grew a
//! package's closure, or brought in a CVE (`agent-docs/flake-page.md`).
//!
//! A run first proves both ends, because a search between unproven ends names a commit whatever the
//! truth is. Each commit is judged by what CI already recorded for it, and otherwise in a VM of the
//! server's own CI, which waits until no other job is queued. A commit that can't be judged (a
//! timeout, an infrastructure error, a check that doesn't exist yet) is skipped, never guessed.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use treat::extract::Extract;

use super::ci::guest::{self, PreparedGuest};
use super::ci::{self, CacheAccess, CheckStatus, Runner};
use super::ci_automation::{self, FlakeChange, Manifest};
use super::ci_cve::{self, CveFinding, CveWhitelist};
use super::ci_graph::{BuildGraph, BuildNodeStatus};
use super::ci_shelter_pins;
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::built_closures::{self, Closures, Derivations, OutputKey};
use crate::server::entities::{project, user};
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::{ClosureDiff, ClosureSnapshot};
use crate::server::projects;
use crate::server::query::statement;
use crate::server::storage::{ProjectPath, now_millis};
use crate::server::typeid::{ProjectId, UserId};
use crate::server::vuln_db::VulnDb;

/// Most commits between the two ends, along first parents.
const MAX_BISECT_CHAIN: usize = 256;

/// Most commits a run tests between its ends.
const MAX_BISECT_STEPS: i32 = 12;

/// Runs of one user that may be queued or running at once.
const MAX_ACTIVE_RUNS: i64 = 2;

const MAX_PREDICATE_BYTES: usize = 128;

/// Changed outputs of the found commit that are kept with the run.
const MAX_CULPRIT_CHANGES: usize = 32;

/// How often a run that waits for the CI slot looks whether other jobs are done.
const IDLE_POLL: Duration = Duration::from_secs(1);

const MIB: f64 = 1024.0 * 1024.0;

/// What a commit must fulfil to be good.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BisectPredicateKind {
    /// The check or package `predicate_value` succeeds; every check and package without a value.
    Check,
    /// No package's closure is more than `predicate_value` MiB larger than at the good revision.
    ClosureDelta,
    /// No package has the CVE `predicate_value`; without a value, no CVE that the same package
    /// lacks at the good revision.
    NoCve,
}

impl BisectPredicateKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::ClosureDelta => "closure_delta",
            Self::NoCve => "no_cve",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "closure_delta" => Self::ClosureDelta,
            "no_cve" => Self::NoCve,
            _ => Self::Check,
        }
    }
}

/// One tested commit of a run. The first two are the good and the bad end.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BisectStepView {
    pub step: i32,
    pub commit_id: String,
    /// `"good"`, `"bad"`, or `"skip"`.
    pub outcome: String,
    /// The outcome comes from an earlier CI job, not from a VM of this run.
    pub reused_cache: bool,
    pub detail: String,
    pub tested_at: DateTime<Utc>,
}

#[treat::schema]
pub struct BisectRunView {
    pub id: i64,
    pub project_path: String,
    pub good_commit: String,
    pub bad_commit: String,
    pub predicate_kind: BisectPredicateKind,
    pub predicate_value: String,
    /// The Nix system whose jobs and outputs count.
    pub system: String,
    /// `"queued"`, `"running"`, `"found"` (`culprit_commit` is the first bad commit),
    /// `"not_found"` (it is among the commits after `last_good` up to `first_bad`, but too many
    /// could not be tested), `"failed"` (nothing can be said, `summary` has the reason), or
    /// `"cancelled"`.
    pub status: String,
    pub total_commits: i32,
    pub max_steps: i32,
    pub steps: Vec<BisectStepView>,
    pub culprit_commit: Option<String>,
    pub culprit_parent: Option<String>,
    /// The newest commit known to be good, once both ends are proven.
    pub last_good: Option<String>,
    /// The oldest commit known to be bad, once both ends are proven.
    pub first_bad: Option<String>,
    /// The outputs that the culprit changed, with what changed in their derivations and closures;
    /// `null` in lists, and when one of the two commits was never evaluated.
    pub culprit_changes: Option<Vec<FlakeChange>>,
    pub summary: Option<String>,
    /// The viewer can't read a private input of these commits, so details are left out.
    pub details_hidden: bool,
    pub can_cancel: bool,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct StartBisectRequest {
    pub good_rev: String,
    pub bad_rev: String,
    pub predicate_kind: BisectPredicateKind,
    pub predicate_value: String,
    pub max_steps: Option<i32>,
    /// Default: the system of the server's own CI, or of the bad commit's newest job.
    pub system: Option<String>,
}

/// The body of `POST ci/bisect`, where the optional fields may be missing.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StartBisectBody {
    good_rev: String,
    bad_rev: String,
    predicate_kind: BisectPredicateKind,
    #[serde(default)]
    predicate_value: String,
    max_steps: Option<i32>,
    system: Option<String>,
}

impl From<StartBisectBody> for StartBisectRequest {
    fn from(body: StartBisectBody) -> Self {
        Self {
            good_rev: body.good_rev,
            bad_rev: body.bad_rev,
            predicate_kind: body.predicate_kind,
            predicate_value: body.predicate_value,
            max_steps: body.max_steps,
            system: body.system,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredBisectStep {
    step: i32,
    commit_id: String,
    outcome: String,
    reused_cache: bool,
    detail: String,
    tested_at_ms: i64,
}

impl From<StoredBisectStep> for BisectStepView {
    fn from(s: StoredBisectStep) -> Self {
        Self {
            step: s.step,
            commit_id: s.commit_id,
            outcome: s.outcome,
            reused_cache: s.reused_cache,
            detail: s.detail,
            tested_at: DateTime::from_timestamp_millis(s.tested_at_ms).unwrap_or_default(),
        }
    }
}

/// Creates the `ci_bisect_runs` table, or adds the columns that an older one lacks.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS ci_bisect_runs (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             created_by_user_id TEXT REFERENCES users (id) ON DELETE SET NULL,
             good_commit TEXT NOT NULL,
             bad_commit TEXT NOT NULL,
             predicate_kind TEXT NOT NULL CHECK (predicate_kind IN ('check', 'closure_delta', 'no_cve')),
             predicate_value TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'found', 'not_found', 'failed', 'cancelled')),
             total_commits INTEGER NOT NULL DEFAULT 0,
             max_steps INTEGER NOT NULL DEFAULT 12,
             steps_json TEXT NOT NULL DEFAULT '[]',
             culprit_commit TEXT,
             culprit_parent TEXT,
             summary TEXT,
             created_at INTEGER NOT NULL,
             finished_at INTEGER,
             target_system TEXT,
             last_good TEXT,
             first_bad TEXT,
             culprit_changes TEXT
         )",
        [],
    ))
    .await?;
    ci::add_missing_columns(
        db,
        "ci_bisect_runs",
        &["target_system", "last_good", "first_bad", "culprit_changes"],
    )
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS idx_ci_bisect_runs_project
         ON ci_bisect_runs (project_id, id DESC)",
        [],
    ))
    .await?;
    Ok(())
}

/// Ends the runs that a stopped server left behind: their searches lived in its memory.
pub async fn mark_interrupted(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "UPDATE ci_bisect_runs
         SET status = 'failed', finished_at = ?,
             summary = 'The server restarted before the run ended. Start it again.'
         WHERE status IN ('queued', 'running')",
        [now_millis().into()],
    ))
    .await?;
    Ok(())
}

/// The first-parent chain `[good, ..., bad]`.
async fn resolve_linear_chain(
    state: &AppState,
    project_path: &ProjectPath,
    good_rev: &str,
    bad_rev: &str,
) -> ApiResult<Vec<String>> {
    let snapshot = state.registry.snapshot(project_path).await?;
    let good = snapshot.resolve(good_rev.trim()).await?;
    let bad = snapshot.resolve(bad_rev.trim()).await?;
    if good == bad {
        return Err(ApiError::bad_request(
            "same_commit",
            "Good and bad revisions resolve to the same commit",
        ));
    }
    let mut chain = vec![bad.hex()];
    let mut cursor = bad;
    while chain.len() <= MAX_BISECT_CHAIN {
        let info = snapshot.commit(&cursor).await?;
        let Some(parent) = info.parents.into_iter().next() else {
            break;
        };
        chain.push(parent.hex());
        if parent == good {
            chain.reverse();
            return Ok(chain);
        }
        cursor = parent;
    }
    Err(ApiError::bad_request(
        "not_ancestor",
        format!(
            "`{good_rev}` is not among the {MAX_BISECT_CHAIN} commits before `{bad_rev}`, \
             following first parents"
        ),
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeOutcome {
    Good,
    Bad,
    Skip,
}

impl ProbeOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Bad => "bad",
            Self::Skip => "skip",
        }
    }
}

/// What a commit was found to be, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Verdict {
    outcome: ProbeOutcome,
    detail: String,
}

fn good(detail: impl Into<String>) -> Verdict {
    Verdict {
        outcome: ProbeOutcome::Good,
        detail: detail.into(),
    }
}

fn bad(detail: impl Into<String>) -> Verdict {
    Verdict {
        outcome: ProbeOutcome::Bad,
        detail: detail.into(),
    }
}

fn skip(detail: impl Into<String>) -> Verdict {
    Verdict {
        outcome: ProbeOutcome::Skip,
        detail: detail.into(),
    }
}

/// A checked [`BisectPredicateKind`] and its value.
#[derive(Clone, Debug, PartialEq)]
enum Predicate {
    EveryCheck,
    /// `unit`, `checks.unit`, `packages.tool`, or with the system in between.
    Output(String),
    MaxGrowth(f64),
    /// In upper case.
    Cve(String),
    NewCve,
}

impl Predicate {
    fn parse(kind: BisectPredicateKind, value: &str) -> ApiResult<Self> {
        let value = value.trim();
        let refuse = |message: &str| Err(ApiError::bad_request("bad_predicate", message));
        if value.len() > MAX_PREDICATE_BYTES {
            return refuse("The condition's value is too long");
        }
        match kind {
            BisectPredicateKind::Check if value.is_empty() => Ok(Self::EveryCheck),
            BisectPredicateKind::Check => Ok(Self::Output(value.to_owned())),
            BisectPredicateKind::ClosureDelta => match value.parse::<f64>() {
                Ok(mib) if mib.is_finite() && mib >= 0.0 => Ok(Self::MaxGrowth(mib)),
                _ => refuse("The largest closure growth is a number of MiB, such as 10"),
            },
            BisectPredicateKind::NoCve if value.is_empty() => Ok(Self::NewCve),
            BisectPredicateKind::NoCve
                if value.contains('-')
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
            {
                Ok(Self::Cve(value.to_ascii_uppercase()))
            }
            BisectPredicateKind::NoCve => refuse("Not a CVE ID such as CVE-2024-37891"),
        }
    }
}

/// The check or package of `system` that `name` means, checks before packages of the same name.
fn find_output<'a>(
    manifest: &'a Manifest,
    system: &str,
    name: &str,
) -> Option<&'a ci_automation::FlakeOutput> {
    ["checks", "packages"].into_iter().find_map(|kind| {
        manifest.outputs.iter().find(|output| {
            output.kind == kind
                && output.system.as_deref() == Some(system)
                && (output.name == name
                    || name == format!("{kind}.{}", output.name)
                    || name == format!("{kind}.{system}.{}", output.name))
        })
    })
}

/// Whether a check's log says that `kind` `name` wrote `nix-support/failed`, by which a build that
/// succeeds in Nix counts as failed.
fn marked_failed(log: &str, kind: &str, name: &str) -> bool {
    let kind = kind.trim_end_matches('s');
    let mark = format!("playpen-nix: the {kind} {name} has nix-support/failed");
    log.lines().any(|line| line.starts_with(&mark))
}

/// The evidence about closures at the good revision that other commits are compared with.
#[derive(Default)]
struct Baseline {
    sizes: BTreeMap<OutputKey, u64>,
    findings: BTreeMap<OutputKey, Vec<CveFinding>>,
}

/// One run's search.
struct Bisect {
    state: AppState,
    run: i64,
    project: ProjectId,
    path: ProjectPath,
    creator: UserId,
    system: String,
    predicate: Predicate,
    /// Loaded once, so that every commit of the run is scanned with the same advisories.
    vulns: Option<Arc<VulnDb>>,
    baseline: Baseline,
    /// What VMs of this run evaluated.
    evaluated: HashMap<String, Manifest>,
    steps: Vec<StoredBisectStep>,
}

/// How a run ended.
enum End {
    Found { culprit: String, parent: String },
    Inconclusive { low: String, high: String },
    Failed(String),
    Cancelled,
}

impl Bisect {
    async fn search(&mut self, chain: &[String], max_steps: i32) -> ApiResult<End> {
        let last = chain.len() - 1;
        for (index, expected, name) in [
            (0, ProbeOutcome::Good, "good"),
            (last, ProbeOutcome::Bad, "bad"),
        ] {
            let Some(verdict) = self.step(&chain[index]).await? else {
                return Ok(End::Cancelled);
            };
            if verdict.outcome == ProbeOutcome::Skip {
                return Ok(End::Failed(format!(
                    "The {name} revision could not be tested: {}",
                    verdict.detail
                )));
            }
            if verdict.outcome != expected {
                return Ok(End::Failed(format!(
                    "The {name} revision is {}: {}",
                    verdict.outcome.as_str(),
                    verdict.detail
                )));
            }
        }
        let (mut low, mut high) = (0, last);
        self.save_range(&chain[low], &chain[high]).await?;
        let mut skipped = HashSet::new();
        for _ in 0..max_steps {
            let middle = low + (high - low) / 2;
            let Some(next) = (low + 1..high)
                .filter(|index| !skipped.contains(index))
                .min_by_key(|index| index.abs_diff(middle))
            else {
                break;
            };
            let Some(verdict) = self.step(&chain[next]).await? else {
                return Ok(End::Cancelled);
            };
            match verdict.outcome {
                ProbeOutcome::Good => low = next,
                ProbeOutcome::Bad => high = next,
                ProbeOutcome::Skip => {
                    skipped.insert(next);
                }
            }
            self.save_range(&chain[low], &chain[high]).await?;
        }
        Ok(if high == low + 1 {
            End::Found {
                culprit: chain[high].clone(),
                parent: chain[low].clone(),
            }
        } else {
            End::Inconclusive {
                low: chain[low].clone(),
                high: chain[high].clone(),
            }
        })
    }

    /// Tests `commit` and records the step; `None` if the run was cancelled.
    async fn step(&mut self, commit: &str) -> ApiResult<Option<Verdict>> {
        if self.is_cancelled().await? {
            return Ok(None);
        }
        let Some((verdict, reused_cache)) = self.probe(commit).await? else {
            return Ok(None);
        };
        self.steps.push(StoredBisectStep {
            step: i32::try_from(self.steps.len() + 1).unwrap_or(i32::MAX),
            commit_id: commit.to_owned(),
            outcome: verdict.outcome.as_str().to_owned(),
            reused_cache,
            detail: verdict.detail.clone(),
            tested_at_ms: now_millis(),
        });
        let steps = serde_json::to_string(&self.steps).map_err(ApiError::internal)?;
        self.update("steps_json = ?", [steps.into()]).await?;
        Ok(Some(verdict))
    }

    /// The verdict on `commit`, and whether it comes from earlier jobs; `None` if the run was
    /// cancelled while it waited.
    async fn probe(&mut self, commit: &str) -> ApiResult<Option<(Verdict, bool)>> {
        // The creator would otherwise learn what an input of this commit does, and may have lost
        // access since the run started.
        let creator = Some(&self.creator);
        let refused =
            ci_shelter_pins::require_ci_output(&self.state, creator, &self.project, commit).await;
        if let Err(error) = refused {
            if error.status.is_server_error() {
                return Err(error);
            }
            return Ok(Some((skip(error.message), true)));
        }
        if let Some(verdict) = self.recorded(commit).await? {
            return Ok(Some((verdict, true)));
        }
        let runner = self
            .state
            .ci
            .clone()
            .filter(|_| self.system == ci_automation::local_system());
        let Some(runner) = runner else {
            return Ok(Some((
                skip(format!(
                    "CI has no result for {} here, and this server can't run one",
                    self.system
                )),
                true,
            )));
        };
        loop {
            if self.is_cancelled().await? {
                return Ok(None);
            }
            if let Some(_slot) = idle_slot(&self.state.db, &runner, &self.system).await? {
                let verdict = self.probe_vm(&runner, commit).await?;
                ci::collect_caches(&self.state, &runner).await;
                return Ok(Some((verdict, false)));
            }
            tokio::time::sleep(IDLE_POLL).await;
        }
    }

    /// The verdict that earlier jobs allow, or `None` if a VM must find it.
    async fn recorded(&mut self, commit: &str) -> ApiResult<Option<Verdict>> {
        match self.predicate.clone() {
            Predicate::EveryCheck => {
                Ok(self
                    .jobs(commit)
                    .await?
                    .into_iter()
                    .next()
                    .map(|job| match job.status {
                        CheckStatus::Passed => good(format!("The {} job passed", job.kind)),
                        _ => bad(format!("The {} job failed", job.kind)),
                    }))
            }
            Predicate::Output(name) => self.recorded_output(commit, &name).await,
            Predicate::MaxGrowth(_) | Predicate::Cve(_) | Predicate::NewCve => {
                let (derivations, closures) = self.recorded_closures(commit).await?;
                self.judge_closures(commit, derivations.as_ref(), closures)
                    .await
            }
        }
    }

    /// The finished checks of `commit` for the run's system, those of trunk first. Deployments,
    /// scratch runs, evaluations, and reproducibility checks say nothing about whether the
    /// commit's checks pass, and a job that timed out or could not run says nothing at all.
    async fn jobs(&self, commit: &str) -> Result<Vec<Job>, DbErr> {
        Job::find_by_statement(statement(
            "SELECT j.kind, j.status,
                    coalesce(j.build_graph, r.build_graph) AS build_graph,
                    coalesce(nullif(j.log, ''), r.log) AS log
             FROM sandbox_jobs j LEFT JOIN proposal_ci_runs r
                 ON r.proposal_id = j.proposal_id AND r.commit_id = j.commit_id
             WHERE j.project_id = ? AND j.commit_id = ? AND j.target_system = ?
             AND j.kind IN ('trunk', 'proposal') AND j.status IN ('passed', 'failed')
             ORDER BY j.kind = 'trunk' DESC, j.id DESC LIMIT 8",
            [
                self.project.as_str().into(),
                commit.into(),
                self.system.as_str().into(),
            ],
        ))
        .all(&self.state.db)
        .await
    }

    async fn recorded_output(&self, commit: &str, name: &str) -> ApiResult<Option<Verdict>> {
        let db = &self.state.db;
        let saved =
            ci_automation::saved_manifest_for_commit(db, self.project.as_str(), commit).await?;
        let Some(saved) = saved else {
            return Ok(None);
        };
        let manifest = ci_automation::decode_stored_manifest(&saved).map_err(ApiError::internal)?;
        let Some(output) = find_output(&manifest, &self.system, name) else {
            return Ok(Some(skip(format!(
                "This commit has no check or package `{name}`"
            ))));
        };
        if let Some(error) = &output.error {
            return Ok(Some(bad(format!("`{name}` does not evaluate: {error}"))));
        }
        let Some(derivation) = output.derivation.as_deref() else {
            return Ok(Some(skip(format!("`{name}` is not a derivation"))));
        };
        for job in self.jobs(commit).await? {
            if marked_failed(&job.log.unwrap_or_default(), &output.kind, &output.name) {
                return Ok(Some(bad(format!(
                    "`{name}` failed in the {} job",
                    job.kind
                ))));
            }
            // A passed job ran every check, but built only the packages that the commit changed.
            if job.status == CheckStatus::Passed && output.kind == "checks" {
                return Ok(Some(good(format!("The {} job passed", job.kind))));
            }
            let graph = job.build_graph.as_deref();
            let built = graph
                .and_then(|graph| BuildGraph::parse(graph).ok())
                .into_iter()
                .flat_map(|graph| graph.nodes)
                .filter(|node| node.drv_path.as_deref() == Some(derivation))
                .map(|node| node.status)
                .next_back();
            match built {
                Some(BuildNodeStatus::Failed) => {
                    return Ok(Some(bad(format!(
                        "`{name}` failed in the {} job",
                        job.kind
                    ))));
                }
                // In a failed job, whether it wrote `nix-support/failed` may have been cut off.
                Some(BuildNodeStatus::Succeeded) if job.status == CheckStatus::Passed => {
                    return Ok(Some(good(format!(
                        "`{name}` built in the {} job",
                        job.kind
                    ))));
                }
                _ => (),
            }
        }
        if output.kind == "packages" {
            let key = (self.system.clone(), output.name.clone());
            let wanted = Derivations::from([(key.clone(), derivation.to_owned())]);
            let project = self.state.registry.get(&self.path).await?;
            let closures = built_closures::closures(db, &project, commit, Some(&wanted)).await?;
            if let Some(closure) = closures.get(&key) {
                return Ok(Some(good(format!(
                    "`{name}` was built for {}",
                    short(&closure.commit)
                ))));
            }
        }
        Ok(None)
    }

    /// What `commit` evaluated to, if that is known, and the closures recorded for it.
    async fn recorded_closures(&self, commit: &str) -> ApiResult<(Option<Derivations>, Closures)> {
        let db = &self.state.db;
        let derivations = match self.evaluated.get(commit) {
            Some(manifest) => Some(built_closures::derivations_of(&manifest.outputs)),
            None => built_closures::derivations(db, self.project.as_str(), commit).await?,
        };
        let project = self.state.registry.get(&self.path).await?;
        let closures = built_closures::closures(db, &project, commit, derivations.as_ref()).await?;
        Ok((derivations, closures))
    }

    /// The packages that must have a closure before a commit is good: all of them for a CVE, and
    /// those that the good revision also has for growth.
    fn needed<'a>(&'a self, derivations: &'a Derivations) -> Vec<(&'a OutputKey, &'a String)> {
        let grows = matches!(self.predicate, Predicate::MaxGrowth(_));
        derivations
            .iter()
            .filter(|(key, _)| self.is_package(key))
            .filter(|(key, _)| {
                !grows || self.baseline_is_unset() || self.baseline.sizes.contains_key(*key)
            })
            .collect()
    }

    /// Whether `key` is a package of the run's system; the dev shell is none.
    fn is_package(&self, (system, attr): &OutputKey) -> bool {
        *system == self.system && !attr.starts_with("devShells.")
    }

    fn baseline_is_unset(&self) -> bool {
        self.steps.is_empty()
    }

    /// Judges `commit` by its closures, or gives `None` while a needed one is missing. The first
    /// commit judged is the good revision, which becomes the baseline.
    async fn judge_closures(
        &mut self,
        commit: &str,
        derivations: Option<&Derivations>,
        closures: Closures,
    ) -> ApiResult<Option<Verdict>> {
        let needed = derivations.map(|derivations| self.needed(derivations));
        if needed.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Some(skip("The commit has no package to compare")));
        }
        let complete = needed
            .as_ref()
            .is_some_and(|needed| needed.iter().all(|(key, _)| closures.contains_key(*key)));
        let needed = needed.map_or(0, |needed| needed.len());
        let closures: Closures = closures
            .into_iter()
            .filter(|(key, _)| self.is_package(key))
            .collect();
        let first = self.baseline_is_unset();
        if first && !complete {
            return Ok(None);
        }
        let verdict = match &self.predicate {
            Predicate::MaxGrowth(limit) => {
                let sizes = closure_sizes(commit, closures).await?;
                if first {
                    self.baseline.sizes = sizes;
                    return Ok(Some(good(
                        "The closures that later commits are compared with",
                    )));
                }
                let growth = sizes
                    .iter()
                    .filter_map(|(key, size)| {
                        let before = self.baseline.sizes.get(key)?;
                        Some((key, (*size as f64 - *before as f64) / MIB))
                    })
                    .max_by(|(_, a), (_, b)| a.total_cmp(b));
                match growth {
                    Some(((_, attr), mib)) if mib > *limit => Some(bad(format!(
                        "The closure of {attr} grew by {mib:.2} MiB, more than {limit} MiB"
                    ))),
                    Some(((_, attr), mib)) if complete => {
                        Some(good(format!("Largest growth: {mib:+.2} MiB ({attr})")))
                    }
                    _ => None,
                }
            }
            Predicate::Cve(_) | Predicate::NewCve => {
                let Some(vulns) = self.vulns.clone() else {
                    return Err(ApiError::internal("a CVE bisect without a database"));
                };
                // A whitelist only hides a CVE, so an accepted one is still where it came in.
                let scans = ci_cve::scan_all(vulns, closures, CveWhitelist::default()).await?;
                if complete && scans.len() < needed {
                    return Ok(Some(skip("A recorded closure can't be read")));
                }
                let findings: BTreeMap<OutputKey, Vec<CveFinding>> = scans
                    .into_iter()
                    .map(|(key, scan)| (key, scan.findings))
                    .collect();
                let hit = findings.iter().find_map(|(key, found)| {
                    let finding = match &self.predicate {
                        Predicate::Cve(id) => found
                            .iter()
                            .find(|finding| finding.cve_id.eq_ignore_ascii_case(id))
                            .cloned(),
                        _ if first => None,
                        _ => {
                            let before = self
                                .baseline
                                .findings
                                .get(key)
                                .map_or(&[][..], Vec::as_slice);
                            ci_cve::diff_findings(before, found).0.into_iter().next()
                        }
                    }?;
                    Some(format!(
                        "{} in {} ({} {})",
                        finding.cve_id, key.1, finding.package, finding.version
                    ))
                });
                if first {
                    self.baseline.findings = findings;
                }
                match hit {
                    Some(hit) => Some(bad(hit)),
                    None if complete => Some(good("No such CVE in the packages")),
                    None => None,
                }
            }
            Predicate::EveryCheck | Predicate::Output(_) => None,
        };
        Ok(verdict)
    }

    /// Tests `commit` in a VM, as a trunk job would.
    async fn probe_vm(&mut self, runner: &Arc<Runner>, commit: &str) -> ApiResult<Verdict> {
        let checkout = match ci::export_source(&self.state, &self.project, commit).await {
            Ok(checkout) => checkout,
            Err(error) => return Ok(skip(format!("The commit could not be exported: {error:#}"))),
        };
        match checkout.has_nix_entrypoint() {
            Ok(true) => (),
            Ok(false) if self.predicate == Predicate::EveryCheck => {
                return Ok(good("The commit has nothing to check"));
            }
            Ok(false) => return Ok(skip("The commit has no flake")),
            Err(error) => return Ok(skip(format!("{error:#}"))),
        }
        let vm = guest::start(
            &self.state,
            runner,
            &checkout,
            None,
            None,
            CacheAccess::Read,
        )
        .await;
        let vm = match vm {
            Ok(vm) => vm,
            Err(error) => return Ok(skip(format!("The VM could not start: {error:#}"))),
        };
        let verdict = self.probe_guest(&vm, &checkout, commit).await;
        vm.close().await;
        verdict
    }

    async fn probe_guest(
        &mut self,
        vm: &PreparedGuest,
        checkout: &ci::Checkout,
        commit: &str,
    ) -> ApiResult<Verdict> {
        let manifest = match ci_automation::evaluate(vm).await {
            Ok((manifest, _)) => manifest,
            Err((status, error)) => {
                let error = error.lines().next().unwrap_or_default();
                let checks = matches!(self.predicate, Predicate::EveryCheck | Predicate::Output(_));
                return Ok(if status == CheckStatus::Failed && checks {
                    bad(format!("The flake does not evaluate: {error}"))
                } else {
                    skip(format!("The evaluation did not finish: {error}"))
                });
            }
        };
        let verdict = match self.predicate.clone() {
            Predicate::EveryCheck => {
                let packages =
                    ci_automation::packages_to_build(&manifest, None, &self.system, false);
                let (status, ..) = guest::check(vm, &packages, None).await;
                let broken = manifest.outputs.iter().find(|output| {
                    output.error.is_some()
                        && output.system.as_deref().is_none_or(|at| at == self.system)
                });
                match (status, broken) {
                    (CheckStatus::Passed, None) => good("Every check and package passed"),
                    (CheckStatus::Passed, Some(output)) => {
                        bad(format!("{}.{} does not evaluate", output.kind, output.name))
                    }
                    (CheckStatus::Failed, _) => bad("A check or package failed"),
                    (status, _) => skip(format!("The check did not finish ({status:?})")),
                }
            }
            Predicate::Output(name) => self.probe_output(vm, &manifest, &name).await,
            Predicate::MaxGrowth(_) | Predicate::Cve(_) | Predicate::NewCve => {
                let derivations = built_closures::derivations_of(&manifest.outputs);
                self.evaluated.insert(commit.to_owned(), manifest);
                return self
                    .probe_closures(vm, checkout, commit, &derivations)
                    .await;
            }
        };
        self.evaluated.insert(commit.to_owned(), manifest);
        Ok(verdict)
    }

    async fn probe_output(&self, vm: &PreparedGuest, manifest: &Manifest, name: &str) -> Verdict {
        let Some(output) = find_output(manifest, &self.system, name) else {
            return skip(format!("This commit has no check or package `{name}`"));
        };
        if let Some(error) = &output.error {
            return bad(format!("`{name}` does not evaluate: {error}"));
        }
        let Some(derivation) = output.derivation.as_deref() else {
            return skip(format!("`{name}` is not a derivation"));
        };
        let (status, log, ..) = guest::check(vm, &[derivation], None).await;
        match status {
            CheckStatus::Passed => good(format!("`{name}` passed")),
            _ if marked_failed(&log, &output.kind, &output.name) => bad(format!("`{name}` failed")),
            // Another check may have failed instead of this one.
            CheckStatus::Failed => match closure_of(vm, derivation).await {
                Ok(true) => good(format!("`{name}` passed, others failed")),
                Ok(false) => bad(format!("`{name}` failed to build")),
                Err(error) => skip(format!("`{name}` could not be looked at: {error:#}")),
            },
            status => skip(format!("The check did not finish ({status:?})")),
        }
    }

    /// Builds the packages whose closures `commit` still needs, records those, and judges again.
    async fn probe_closures(
        &mut self,
        vm: &PreparedGuest,
        checkout: &ci::Checkout,
        commit: &str,
        derivations: &Derivations,
    ) -> ApiResult<Verdict> {
        let (_, recorded) = self.recorded_closures(commit).await?;
        let missing: Vec<(String, String, String)> = self
            .needed(derivations)
            .into_iter()
            .filter(|(key, _)| !recorded.contains_key(*key))
            .map(|((system, attr), derivation)| (derivation.clone(), attr.clone(), system.clone()))
            .collect();
        let mut problem = None;
        if !missing.is_empty() {
            let mut packages: Vec<&str> = missing.iter().map(|(drv, ..)| drv.as_str()).collect();
            packages.sort_unstable();
            packages.dedup();
            let (status, ..) = guest::check(vm, &packages, None).await;
            if matches!(status, CheckStatus::Error) {
                return Ok(skip("The packages could not be built"));
            }
            // One at a time: a package that failed, or is too large to record, fails its call.
            for package in packages {
                let snapshot = match guest::snapshots(vm, &[package]).await {
                    Ok(snapshot) => snapshot,
                    Err(error) => {
                        problem = Some(format!("{error:#}"));
                        continue;
                    }
                };
                let recorded = ci_automation::record_proposal_snapshots(
                    &checkout.project,
                    commit,
                    &missing,
                    &snapshot,
                );
                if let Err(error) = recorded.await {
                    problem = Some(format!("{error:#}"));
                }
            }
        }
        let (derivations, closures) = self.recorded_closures(commit).await?;
        let verdict = self
            .judge_closures(commit, derivations.as_ref(), closures)
            .await?;
        Ok(verdict.unwrap_or_else(|| match problem {
            Some(problem) => skip(format!("A closure could not be read: {problem}")),
            None => skip("Not every package has a closure: one doesn't build, or it is too large"),
        }))
    }

    /// The outputs that differ between `parent` and `culprit`, the ones of the run's system first.
    async fn changes(&self, parent: &str, culprit: &str) -> ApiResult<Option<Vec<FlakeChange>>> {
        let mut stored = Vec::new();
        for commit in [parent, culprit] {
            if self.evaluated.contains_key(commit) {
                stored.push(None);
                continue;
            }
            let db = &self.state.db;
            let saved =
                ci_automation::saved_manifest_for_commit(db, self.project.as_str(), commit).await?;
            let Some(saved) = saved else {
                return Ok(None);
            };
            let manifest =
                ci_automation::decode_stored_manifest(&saved).map_err(ApiError::internal)?;
            stored.push(Some(manifest));
        }
        let manifest = |index: usize, commit: &str| {
            stored[index]
                .as_ref()
                .or_else(|| self.evaluated.get(commit))
        };
        let (Some(before), Some(after)) = (manifest(0, parent), manifest(1, culprit)) else {
            return Ok(None);
        };
        let mut changes = ci_automation::compare(before, after);
        changes.sort_by_key(|change| {
            Reverse((
                change.system.as_deref() == Some(self.system.as_str()),
                matches!(change.kind.as_str(), "packages" | "checks"),
            ))
        });
        changes.truncate(MAX_CULPRIT_CHANGES);
        let (_, old) = self.recorded_closures(parent).await?;
        let (_, new) = self.recorded_closures(culprit).await?;
        for change in &mut changes {
            let key = (
                change.system.clone().unwrap_or_default(),
                change.name.clone(),
            );
            if change.kind == "packages"
                && let (Some(old), Some(new)) = (old.get(&key), new.get(&key))
                && let (Ok(old), Ok(new)) = (
                    ClosureSnapshot::parse(&old.json),
                    ClosureSnapshot::parse(&new.json),
                )
            {
                change.closure_diff = Some(ClosureDiff::between(&old, &new));
            }
        }
        Ok(Some(changes))
    }

    async fn is_cancelled(&self) -> Result<bool, DbErr> {
        let row = self
            .state
            .db
            .query_one_raw(statement(
                "SELECT 1 FROM ci_bisect_runs WHERE id = ? AND status = 'running'",
                [self.run.into()],
            ))
            .await?;
        // Its project may have been deleted.
        Ok(row.is_none())
    }

    async fn save_range(&self, low: &str, high: &str) -> Result<(), DbErr> {
        self.update("last_good = ?, first_bad = ?", [low.into(), high.into()])
            .await
    }

    /// Sets `columns` of the run while it isn't cancelled.
    async fn update(
        &self,
        columns: &str,
        values: impl IntoIterator<Item = sea_orm::Value>,
    ) -> Result<(), DbErr> {
        self.state
            .db
            .execute_raw(statement(
                format!("UPDATE ci_bisect_runs SET {columns} WHERE id = ? AND status = 'running'"),
                values.into_iter().chain([self.run.into()]),
            ))
            .await?;
        Ok(())
    }

    async fn finish(&self, end: End) -> ApiResult<()> {
        let tested = self.steps.len();
        let (status, culprit, parent, changes, summary) = match end {
            End::Cancelled => return Ok(()),
            End::Found { culprit, parent } => {
                let changes = self.changes(&parent, &culprit).await?;
                let changes = changes
                    .map(|changes| serde_json::to_string(&changes))
                    .transpose()
                    .map_err(ApiError::internal)?;
                let summary = format!(
                    "The first bad commit is {}; its parent {} is good. Tested {tested} commits.",
                    short(&culprit),
                    short(&parent),
                );
                ("found", Some(culprit), Some(parent), changes, summary)
            }
            End::Inconclusive { low, high } => {
                let skipped = self
                    .steps
                    .iter()
                    .filter(|step| step.outcome == "skip")
                    .count();
                let summary = format!(
                    "The first bad commit is after {} and not after {}. Tested {tested} commits, of \
                     which {skipped} could not be judged.",
                    short(&low),
                    short(&high),
                );
                ("not_found", None, None, None, summary)
            }
            End::Failed(reason) => ("failed", None, None, None, reason),
        };
        self.update(
            "status = ?, culprit_commit = ?, culprit_parent = ?, culprit_changes = ?, summary = ?,
             finished_at = ?",
            [
                status.into(),
                culprit.into(),
                parent.into(),
                changes.into(),
                summary.into(),
                now_millis().into(),
            ],
        )
        .await?;
        Ok(())
    }
}

#[derive(FromQueryResult)]
struct Job {
    kind: String,
    status: CheckStatus,
    build_graph: Option<String>,
    log: Option<String>,
}

fn short(commit: &str) -> &str {
    commit.get(..12).unwrap_or(commit)
}

/// The CI slot, if it is free and no job waits for it. Bisects come after every other job.
async fn idle_slot(
    db: &DatabaseConnection,
    runner: &Runner,
    system: &str,
) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, DbErr> {
    let sql = format!(
        "SELECT 1 FROM sandbox_jobs j
         WHERE j.status = 'queued' AND j.kind <> 'effect' AND j.target_system = ? AND {} LIMIT 1",
        super::ci_runners::local_serves("j.project_id")
    );
    let waiting = db.query_one_raw(statement(sql, [system.into()])).await?;
    if waiting.is_some() {
        return Ok(None);
    }
    Ok(runner.slot.clone().try_acquire_owned().ok())
}

/// The total size of each closure that can be read.
async fn closure_sizes(commit: &str, closures: Closures) -> ApiResult<BTreeMap<OutputKey, u64>> {
    let commit = commit.to_owned();
    tokio::task::spawn_blocking(move || {
        closures
            .into_iter()
            .map(|(key, closure)| {
                let closure = ClosureSnapshot::parse(&closure.json).map_err(|error| {
                    ApiError::internal(format!("closure of {} at {commit}: {error:#}", key.1))
                })?;
                let size = closure.closure.iter().map(|entry| entry.nar_size);
                Ok((key, size.fold(0, u64::saturating_add)))
            })
            .collect()
    })
    .await
    .map_err(ApiError::internal)?
}

/// Whether `derivation` has an output in the VM's store.
async fn closure_of(vm: &PreparedGuest, derivation: &str) -> anyhow::Result<bool> {
    #[derive(Deserialize)]
    struct Snapshots {
        snapshots: Vec<serde::de::IgnoredAny>,
    }
    let bytes = guest::snapshots(vm, &[derivation]).await?;
    let found: Snapshots = serde_json::from_slice(&bytes)?;
    Ok(!found.snapshots.is_empty())
}

#[derive(FromQueryResult)]
struct BisectRow {
    id: i64,
    created_by_user_id: Option<String>,
    good_commit: String,
    bad_commit: String,
    predicate_kind: String,
    predicate_value: String,
    target_system: Option<String>,
    status: String,
    total_commits: i64,
    max_steps: i64,
    steps_json: String,
    culprit_commit: Option<String>,
    culprit_parent: Option<String>,
    last_good: Option<String>,
    first_bad: Option<String>,
    culprit_changes: Option<String>,
    summary: Option<String>,
    created_at: i64,
    finished_at: Option<i64>,
}

const COLUMNS: &str = "id, created_by_user_id, good_commit, bad_commit, predicate_kind,
    predicate_value, target_system, status, total_commits, max_steps, steps_json, culprit_commit,
    culprit_parent, last_good, first_bad, culprit_changes, summary, created_at, finished_at";

/// Shows runs of one project to one viewer.
struct Viewer<'a> {
    state: &'a AppState,
    user: &'a user::Model,
    project: &'a project::Model,
    maintainer: bool,
    /// Whether the viewer may see the CI output of a commit.
    visible: HashMap<String, bool>,
}

impl<'a> Viewer<'a> {
    async fn new(
        state: &'a AppState,
        user: &'a user::Model,
        project: &'a project::Model,
    ) -> ApiResult<Self> {
        Ok(Self {
            state,
            user,
            project,
            maintainer: projects::can_maintain(&state.db, &project.id, user).await?,
            visible: HashMap::new(),
        })
    }

    async fn sees(&mut self, commit: &str) -> ApiResult<bool> {
        if let Some(visible) = self.visible.get(commit) {
            return Ok(*visible);
        }
        let visible = ci_shelter_pins::may_see_ci_output(
            self.state,
            Some(&self.user.id),
            self.project,
            commit,
        )
        .await?;
        self.visible.insert(commit.to_owned(), visible);
        Ok(visible)
    }

    async fn view(&mut self, row: BisectRow, with_changes: bool) -> ApiResult<BisectRunView> {
        let mut steps: Vec<StoredBisectStep> =
            serde_json::from_str(&row.steps_json).map_err(ApiError::internal)?;
        let mut hidden = false;
        for step in &mut steps {
            if !self.sees(&step.commit_id).await? {
                hidden = true;
                step.detail.clear();
            }
        }
        let changes = row.culprit_changes.filter(|_| with_changes && !hidden);
        let active = matches!(row.status.as_str(), "queued" | "running");
        let own = row.created_by_user_id.as_deref() == Some(self.user.id.as_str());
        Ok(BisectRunView {
            id: row.id,
            project_path: self.project.path.clone(),
            good_commit: row.good_commit,
            bad_commit: row.bad_commit,
            predicate_kind: BisectPredicateKind::parse(&row.predicate_kind),
            predicate_value: row.predicate_value,
            system: row
                .target_system
                .unwrap_or_else(|| ci_automation::local_system().to_owned()),
            status: row.status,
            total_commits: row.total_commits as i32,
            max_steps: row.max_steps as i32,
            steps: steps.into_iter().map(BisectStepView::from).collect(),
            culprit_commit: row.culprit_commit,
            culprit_parent: row.culprit_parent,
            last_good: row.last_good,
            first_bad: row.first_bad,
            culprit_changes: changes
                .map(|changes| serde_json::from_str(&changes))
                .transpose()
                .map_err(ApiError::internal)?,
            // The reason of a failed run quotes a step's detail.
            summary: row.summary.filter(|_| !hidden),
            details_hidden: hidden,
            can_cancel: active && (own || self.maintainer),
            created_at: DateTime::from_timestamp_millis(row.created_at).unwrap_or_default(),
            finished_at: row.finished_at.and_then(DateTime::from_timestamp_millis),
        })
    }
}

/// The system whose results a run without one uses.
async fn default_system(state: &AppState, project: &ProjectId, bad: &str) -> Result<String, DbErr> {
    let local = ci_automation::local_system();
    if state.ci.is_some() {
        return Ok(local.to_owned());
    }
    let row = state
        .db
        .query_one_raw(statement(
            "SELECT target_system FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND kind IN ('trunk', 'proposal')
             ORDER BY target_system = ? DESC, id DESC LIMIT 1",
            [project.as_str().into(), bad.into(), local.into()],
        ))
        .await?;
    match row {
        Some(row) => row.try_get_by_index(0),
        None => Ok(local.to_owned()),
    }
}

/// Starts a run and its background search for `caller`, who must be able to see the CI output of
/// both ends.
pub(crate) async fn start_bisect_inner(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    req: StartBisectRequest,
) -> ApiResult<BisectRunView> {
    let project = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let predicate = Predicate::parse(req.predicate_kind, &req.predicate_value)?;
    let vulns = match predicate {
        Predicate::Cve(_) | Predicate::NewCve => {
            let db = state.vuln_db.get().await.ready();
            Some(db.map_err(|error| ApiError::conflict("no_vulnerability_database", error))?)
        }
        _ => None,
    };
    let chain = resolve_linear_chain(state, project_path, &req.good_rev, &req.bad_rev).await?;
    let (good, bad) = (&chain[0], &chain[chain.len() - 1]);
    for commit in [good, bad] {
        ci_shelter_pins::require_ci_output(state, Some(&caller.id), &project.id, commit).await?;
    }
    let system = match req.system.as_deref().map(str::trim) {
        None | Some("") => default_system(state, &project.id, bad).await?,
        Some(system) if system.len() <= 64 => system.to_owned(),
        Some(_) => return Err(ApiError::bad_request("bad_system", "Not a Nix system")),
    };
    let max_steps = req
        .max_steps
        .unwrap_or(MAX_BISECT_STEPS)
        .clamp(1, MAX_BISECT_STEPS);
    // One statement, so that requests at the same time can't all pass the limit.
    let inserted = state
        .db
        .execute_raw(statement(
            "INSERT INTO ci_bisect_runs
                 (project_id, created_by_user_id, good_commit, bad_commit, predicate_kind,
                  predicate_value, target_system, status, total_commits, max_steps, created_at)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?9, ?10
             WHERE (SELECT count(*) FROM ci_bisect_runs
                    WHERE created_by_user_id = ?2 AND status IN ('queued', 'running')) < ?11",
            [
                project.id.as_str().into(),
                caller.id.as_str().into(),
                good.as_str().into(),
                bad.as_str().into(),
                req.predicate_kind.as_str().into(),
                req.predicate_value.trim().into(),
                system.as_str().into(),
                (chain.len() as i64).into(),
                i64::from(max_steps).into(),
                now_millis().into(),
                MAX_ACTIVE_RUNS.into(),
            ],
        ))
        .await?;
    if inserted.rows_affected() == 0 {
        return Err(ApiError::conflict(
            "too_many_bisects",
            format!("You have {MAX_ACTIVE_RUNS} bisects running; wait for one or cancel it"),
        ));
    }
    let run = inserted.last_insert_id() as i64;
    let mut bisect = Bisect {
        state: state.clone(),
        run,
        project: project.id.clone(),
        path: project_path.clone(),
        creator: caller.id.clone(),
        system,
        predicate,
        vulns,
        baseline: Baseline::default(),
        evaluated: HashMap::new(),
        steps: Vec::new(),
    };
    tokio::spawn(async move {
        let end = match bisect.search(&chain, max_steps).await {
            Ok(end) => end,
            Err(error) => {
                tracing::error!(run, %error, "bisect failed");
                End::Failed("The server could not finish the run".to_owned())
            }
        };
        if let Err(error) = bisect.finish(end).await {
            tracing::error!(run, %error, "could not save the end of a bisect");
        }
    });
    get_bisect_run_inner(state, caller, &project, run).await
}

pub(crate) async fn list_bisect_runs_inner(
    state: &AppState,
    caller: &user::Model,
    project: &project::Model,
    limit: i64,
) -> ApiResult<Vec<BisectRunView>> {
    let rows = BisectRow::find_by_statement(statement(
        format!(
            "SELECT {COLUMNS} FROM ci_bisect_runs WHERE project_id = ? ORDER BY id DESC LIMIT ?"
        ),
        [project.id.as_str().into(), limit.clamp(1, 50).into()],
    ))
    .all(&state.db)
    .await?;
    let mut viewer = Viewer::new(state, caller, project).await?;
    let mut views = Vec::with_capacity(rows.len());
    for row in rows {
        views.push(viewer.view(row, false).await?);
    }
    Ok(views)
}

pub(crate) async fn get_bisect_run_inner(
    state: &AppState,
    caller: &user::Model,
    project: &project::Model,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let row = BisectRow::find_by_statement(statement(
        format!("SELECT {COLUMNS} FROM ci_bisect_runs WHERE id = ? AND project_id = ?"),
        [run_id.into(), project.id.as_str().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::not_found(
            "bisect_not_found",
            format!("bisect run #{run_id} not found"),
        )
    })?;
    Viewer::new(state, caller, project)
        .await?
        .view(row, true)
        .await
}

/// Cancels a run that `caller` started, or any run of a project that they maintain.
pub(crate) async fn cancel_bisect_run_inner(
    state: &AppState,
    caller: &user::Model,
    project: &project::Model,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let run = get_bisect_run_inner(state, caller, project, run_id).await?;
    if !matches!(run.status.as_str(), "queued" | "running") {
        return Ok(run);
    }
    if !run.can_cancel {
        return Err(ApiError::forbidden(
            "Only who started a bisect, or a maintainer of the project, can cancel it",
        ));
    }
    state
        .db
        .execute_raw(statement(
            "UPDATE ci_bisect_runs SET status = 'cancelled', finished_at = ?
             WHERE id = ? AND status IN ('queued', 'running')",
            [now_millis().into(), run_id.into()],
        ))
        .await?;
    get_bisect_run_inner(state, caller, project, run_id).await
}

/// Cancels the runs of the banned `user`.
pub(crate) async fn stop_runs_of(state: &AppState, user: &UserId) -> ApiResult<()> {
    let sql = "UPDATE ci_bisect_runs SET status = 'cancelled', finished_at = ?
               WHERE created_by_user_id = ? AND status IN ('queued', 'running')";
    let values = [now_millis().into(), user.as_str().into()];
    state.db.execute_raw(statement(sql, values)).await?;
    Ok(())
}

/// Starts an automated Nix bisect run over `[good_rev..bad_rev]`.
#[treat::rpc(browser)]
pub async fn start_bisect(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    req: StartBisectRequest,
) -> ApiResult<BisectRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    start_bisect_inner(state, viewer.user(), &project_path, req).await
}

/// Lists recent bisect runs for a project.
#[treat::rpc(browser)]
pub async fn project_bisect_runs(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<Vec<BisectRunView>> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    list_bisect_runs_inner(state, viewer.user(), &project, 10).await
}

/// Reads a single bisect run's status and probed steps, and what its culprit changed.
#[treat::rpc(browser)]
pub async fn get_bisect_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    get_bisect_run_inner(state, viewer.user(), &project, run_id).await
}

/// Cancels an active bisect run.
#[treat::rpc(browser)]
pub async fn cancel_bisect_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let project = access::readable(&state.db, &viewer.user().id, &path).await?;
    cancel_bisect_run_inner(state, viewer.user(), &project, run_id).await
}
