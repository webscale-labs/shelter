//! Automated Nix bisect workflow (`agent-docs/nix-forge-ux-plan.md` §8.3).
//!
//! Walks the linear first-parent commit chain between a known-good revision and a known-bad
//! revision, evaluating midpoints cache-first (reusing existing `sandbox_jobs`,
//! `shelter_closures`, and `shelter_cve_reports`) and falling back to offline Playpen VMs when a
//! local runner is configured, to pinpoint the exact first bad commit and its parent.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use jj_lib::object_id::ObjectId as _;
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use serde::{Deserialize, Serialize};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci::{self, CacheAccess, CheckStatus};
use crate::server::ci_guest as guest;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::ClosureSnapshot;
use crate::server::query::statement;
use crate::server::storage::{ProjectId as StorageProjectId, ProjectPath, now_millis};
use crate::server::typeid::ProjectId;

/// Maximum commits walked along the first-parent chain from `bad` to `good`.
const MAX_BISECT_CHAIN: usize = 256;

/// Hard upper bound on binary search probe steps per bisect run.
const MAX_BISECT_STEPS: i32 = 12;

/// Predicate evaluated at each bisect midpoint.
#[treat::schema(rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BisectPredicateKind {
    /// Checks whether CI check(s) pass (optionally filtering to a specific output/check name).
    Check,
    /// Checks whether runtime closure growth vs. `good_commit` stays within `predicate_value` MiB.
    ClosureDelta,
    /// Checks whether the commit is free of CVE `predicate_value` (or any CVE when empty).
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

/// One tested commit during a bisect run.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BisectStepView {
    pub step: i32,
    pub commit_id: String,
    /// `"good"`, `"bad"`, or `"skip"`.
    pub outcome: String,
    pub reused_cache: bool,
    pub detail: String,
    pub tested_at: DateTime<Utc>,
}

/// Persisted bisect run status and history.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BisectRunView {
    pub id: i64,
    pub project_path: String,
    pub good_commit: String,
    pub bad_commit: String,
    pub predicate_kind: BisectPredicateKind,
    pub predicate_value: String,
    /// `"queued"`, `"running"`, `"found"`, `"not_found"`, `"failed"`, or `"cancelled"`.
    pub status: String,
    pub total_commits: i32,
    pub max_steps: i32,
    pub steps: Vec<BisectStepView>,
    pub culprit_commit: Option<String>,
    pub culprit_parent: Option<String>,
    pub summary: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// Request payload to launch a bisect run (shared by Treat RPC and REST API).
#[treat::schema]
#[derive(Clone, Debug)]
pub struct StartBisectRequest {
    pub good_rev: String,
    pub bad_rev: String,
    pub predicate_kind: BisectPredicateKind,
    pub predicate_value: String,
    pub max_steps: Option<i32>,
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
            tested_at: DateTime::from_timestamp_millis(s.tested_at_ms).unwrap_or_else(Utc::now),
        }
    }
}

/// Creates the `ci_bisect_runs` table if it does not exist.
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
             finished_at INTEGER
         )",
        [],
    ))
    .await?;
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS idx_ci_bisect_runs_project
         ON ci_bisect_runs (project_id, id DESC)",
        [],
    ))
    .await?;
    Ok(())
}

/// Resolves the linear first-parent commit chain `[good, ..., bad]` from `bad` back to `good`.
async fn resolve_linear_chain(
    state: &AppState,
    project_path: &ProjectPath,
    good_rev: &str,
    bad_rev: &str,
) -> ApiResult<Vec<String>> {
    let snapshot = state.registry.snapshot(project_path).await?;
    let good = snapshot.resolve(good_rev.trim()).await?;
    let bad = snapshot.resolve(bad_rev.trim()).await?;
    let good_hex = good.hex();
    let bad_hex = bad.hex();
    if good_hex == bad_hex {
        return Err(ApiError::bad_request(
            "same_commit",
            "Good and bad revisions resolve to the same commit",
        ));
    }

    let mut reversed = vec![bad_hex.clone()];
    let mut cursor = bad;
    let mut seen = HashSet::new();
    seen.insert(bad_hex);
    let mut reached_good = false;

    for _ in 0..MAX_BISECT_CHAIN {
        let info = snapshot.commit(&cursor).await?;
        let Some(first_parent) = info.parents.first() else {
            break;
        };
        let parent_hex = first_parent.hex();
        if !seen.insert(parent_hex.clone()) {
            break;
        }
        reversed.push(parent_hex.clone());
        if parent_hex == good_hex {
            reached_good = true;
            break;
        }
        cursor = first_parent.clone();
    }

    if !reached_good {
        return Err(ApiError::bad_request(
            "not_ancestor",
            format!(
                "Could not walk a linear first-parent chain of at most {MAX_BISECT_CHAIN} commits \
                 from `{bad_rev}` back to `{good_rev}`"
            ),
        ));
    }

    reversed.reverse();
    Ok(reversed)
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

/// Checks cached CI / closure / CVE records for `(project_id, commit_id)`.
async fn probe_cached(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    good_commit: &str,
    commit_id: &str,
    kind: BisectPredicateKind,
    value: &str,
) -> Option<(ProbeOutcome, String)> {
    match kind {
        BisectPredicateKind::Check => {
            #[derive(FromQueryResult)]
            struct JobRow {
                status: String,
                manifest: Option<String>,
            }
            let row = JobRow::find_by_statement(statement(
                "SELECT status, manifest FROM sandbox_jobs
                 WHERE project_id = ? AND commit_id = ?
                   AND status IN ('passed', 'failed', 'timed_out')
                 ORDER BY id DESC LIMIT 1",
                [project_id.as_str().into(), commit_id.into()],
            ))
            .one(&state.db)
            .await
            .ok()
            .flatten()?;

            let filter = value.trim();
            if !filter.is_empty()
                && let Some(manifest_json) = row.manifest.as_deref()
                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(manifest_json)
            {
                // Inspect named check/package evaluation errors in the manifest if present.
                if let Some(outputs) = parsed.get("outputs").and_then(|v| v.as_array()) {
                    for out in outputs {
                        let name = out.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let kind_s = out.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                        if name == filter || format!("{kind_s}.{name}") == filter {
                            let ok = out.get("error").is_none()
                                || out.get("error").is_some_and(serde_json::Value::is_null);
                            if !ok {
                                return Some((
                                    ProbeOutcome::Bad,
                                    format!("Cached evaluation error on `{filter}`"),
                                ));
                            }
                        }
                    }
                }
            }

            if row.status == "passed" {
                Some((ProbeOutcome::Good, "Cached CI job passed".to_owned()))
            } else {
                Some((
                    ProbeOutcome::Bad,
                    format!("Cached CI job status: {}", row.status),
                ))
            }
        }
        BisectPredicateKind::ClosureDelta => {
            let max_mib: f64 = value.trim().parse().unwrap_or(0.0);
            let max_bytes = (max_mib * 1024.0 * 1024.0) as i64;
            let storage_pid = StorageProjectId::new(*project_id.uuid().as_bytes());
            let Ok(project) = state.registry.get(project_path).await else {
                return None;
            };
            let good_snaps = project
                .storage
                .read_closure_snapshots(storage_pid, good_commit)
                .await
                .ok()?;
            let cur_snaps = project
                .storage
                .read_closure_snapshots(storage_pid, commit_id)
                .await
                .ok()?;
            if good_snaps.is_empty() || cur_snaps.is_empty() {
                return None;
            }
            let total_size = |map: &std::collections::BTreeMap<(String, String), String>| -> i64 {
                map.values()
                    .filter_map(|j| ClosureSnapshot::parse(j).ok())
                    .map(|s| s.closure.iter().map(|e| e.nar_size as i64).sum::<i64>())
                    .sum()
            };
            let base = total_size(&good_snaps);
            let cur = total_size(&cur_snaps);
            let delta = cur - base;
            let delta_mib = delta as f64 / (1024.0 * 1024.0);
            if delta > max_bytes {
                Some((
                    ProbeOutcome::Bad,
                    format!("Closure grew by {delta_mib:+.2} MiB (limit {max_mib:.1} MiB)"),
                ))
            } else {
                Some((
                    ProbeOutcome::Good,
                    format!("Closure delta {delta_mib:+.2} MiB within {max_mib:.1} MiB limit"),
                ))
            }
        }
        BisectPredicateKind::NoCve => {
            #[derive(FromQueryResult)]
            struct CveRow {
                findings_json: String,
            }
            let rows = CveRow::find_by_statement(statement(
                "SELECT findings_json FROM shelter_cve_reports
                 WHERE project_id = ? AND commit_id = ?",
                [project_id.as_str().into(), commit_id.into()],
            ))
            .all(&state.db)
            .await
            .ok()?;
            if rows.is_empty() {
                return None;
            }
            let needle = value.trim().to_ascii_uppercase();
            let mut matched = None;
            for r in rows {
                let findings: Vec<crate::server::ci_cve::CveFinding> =
                    serde_json::from_str(&r.findings_json).unwrap_or_default();
                for f in findings {
                    if needle.is_empty() || f.cve_id.eq_ignore_ascii_case(&needle) {
                        matched = Some(format!("{} ({} {})", f.cve_id, f.package, f.version));
                        break;
                    }
                }
                if matched.is_some() {
                    break;
                }
            }
            if let Some(hit) = matched {
                Some((ProbeOutcome::Bad, format!("Cached CVE match: {hit}")))
            } else {
                Some((ProbeOutcome::Good, "Cached CVE scan clean".to_owned()))
            }
        }
    }
}

/// Probes an uncached commit inside an offline Playpen VM when a local runner is available.
async fn probe_via_playpen(
    state: &AppState,
    project_id: &ProjectId,
    commit_id: &str,
    kind: BisectPredicateKind,
) -> Option<(ProbeOutcome, String)> {
    let runner = state.ci.as_ref()?;
    let Ok(_permit) = runner.slot.acquire().await else {
        return None;
    };
    let Ok(checkout) = ci::export_source(state, project_id, commit_id).await else {
        return Some((
            ProbeOutcome::Skip,
            "Could not export commit source".to_owned(),
        ));
    };
    if !checkout.has_flake().unwrap_or(false) {
        return Some((ProbeOutcome::Skip, "Commit has no flake.nix".to_owned()));
    }
    let Ok(guest) = guest::start(
        state,
        runner,
        project_id,
        &checkout.source(),
        &checkout.cache(),
        CacheAccess::Read,
    )
    .await
    else {
        return Some((
            ProbeOutcome::Skip,
            "Could not boot offline Playpen VM for commit".to_owned(),
        ));
    };

    let outcome = match kind {
        BisectPredicateKind::Check => {
            let (status, _log, _report, _graph) =
                guest::check_with_options(&guest, &[], false, None).await;
            if status == CheckStatus::Passed {
                (
                    ProbeOutcome::Good,
                    "Offline Playpen check passed".to_owned(),
                )
            } else {
                (
                    ProbeOutcome::Bad,
                    format!("Offline Playpen check returned {status:?}"),
                )
            }
        }
        BisectPredicateKind::ClosureDelta | BisectPredicateKind::NoCve => {
            // Evaluate to see if the commit even builds cleanly; full closure/CVE scans require
            // building outputs so we surface a clear skip if no cached snapshot exists.
            match guest::evaluate(&guest).await {
                Ok(_) => (
                    ProbeOutcome::Skip,
                    "No cached closure/CVE snapshot for commit; run trunk CI first".to_owned(),
                ),
                Err((_, msg)) => (
                    ProbeOutcome::Skip,
                    format!(
                        "Evaluation failed at midpoint: {}",
                        msg.lines().next().unwrap_or("")
                    ),
                ),
            }
        }
    };
    guest.close().await;
    Some(outcome)
}

async fn is_cancelled(db: &DatabaseConnection, run_id: i64) -> bool {
    db.query_one_raw(statement(
        "SELECT status FROM ci_bisect_runs WHERE id = ?",
        [run_id.into()],
    ))
    .await
    .ok()
    .flatten()
    .and_then(|r| r.try_get_by_index::<String>(0).ok())
    .is_some_and(|s| s == "cancelled")
}

async fn update_run_progress(
    db: &DatabaseConnection,
    run_id: i64,
    status: &str,
    steps: &[StoredBisectStep],
    culprit_commit: Option<&str>,
    culprit_parent: Option<&str>,
    summary: Option<&str>,
    finished_at: Option<i64>,
) {
    let steps_json = serde_json::to_string(steps).unwrap_or_else(|_| "[]".to_owned());
    let _ = db
        .execute_raw(statement(
            "UPDATE ci_bisect_runs
             SET status = ?, steps_json = ?, culprit_commit = ?, culprit_parent = ?,
                 summary = ?, finished_at = ?
             WHERE id = ? AND status <> 'cancelled'",
            [
                status.into(),
                steps_json.into(),
                culprit_commit.into(),
                culprit_parent.into(),
                summary.into(),
                finished_at.into(),
                run_id.into(),
            ],
        ))
        .await;
}

/// Pure binary-search loop over `chain` (`[good, ..., bad]`) calling `probe` for each midpoint.
async fn run_bisect_job(
    state: AppState,
    run_id: i64,
    project_id: ProjectId,
    project_path: ProjectPath,
    chain: Vec<String>,
    predicate_kind: BisectPredicateKind,
    predicate_value: String,
    max_steps: i32,
) {
    let mut steps: Vec<StoredBisectStep> = Vec::new();
    update_run_progress(
        &state.db,
        run_id,
        "running",
        &steps,
        None,
        None,
        Some("Bisect running…"),
        None,
    )
    .await;

    let good_commit = chain[0].clone();
    let mut lo: usize = 0;
    let mut hi: usize = chain.len() - 1;
    let mut skipped: HashSet<usize> = HashSet::new();

    while hi > lo + 1 && (steps.len() as i32) < max_steps {
        if is_cancelled(&state.db, run_id).await {
            return;
        }
        // Pick the nearest unskipped index to the midpoint of `(lo, hi)`.
        let target = lo + (hi - lo) / 2;
        let Some(mid) = ((lo + 1)..hi)
            .filter(|i| !skipped.contains(i))
            .min_by_key(|&i| i.abs_diff(target))
        else {
            break;
        };

        let commit = &chain[mid];
        let (outcome, reused_cache, detail) = if let Some((o, d)) = probe_cached(
            &state,
            &project_id,
            &project_path,
            &good_commit,
            commit,
            predicate_kind,
            &predicate_value,
        )
        .await
        {
            (o, true, d)
        } else if let Some((o, d)) =
            probe_via_playpen(&state, &project_id, commit, predicate_kind).await
        {
            (o, false, d)
        } else {
            (
                ProbeOutcome::Skip,
                false,
                "No cached CI result and no local Playpen runner configured".to_owned(),
            )
        };

        steps.push(StoredBisectStep {
            step: (steps.len() + 1) as i32,
            commit_id: commit.clone(),
            outcome: outcome.as_str().to_owned(),
            reused_cache,
            detail,
            tested_at_ms: now_millis(),
        });

        match outcome {
            ProbeOutcome::Good => lo = mid,
            ProbeOutcome::Bad => hi = mid,
            ProbeOutcome::Skip => {
                skipped.insert(mid);
            }
        }

        update_run_progress(
            &state.db,
            run_id,
            "running",
            &steps,
            None,
            None,
            Some(&format!(
                "Narrowed range to {} candidate commit(s) after {} step(s)",
                hi - lo,
                steps.len()
            )),
            None,
        )
        .await;
    }

    if is_cancelled(&state.db, run_id).await {
        return;
    }

    let now = now_millis();
    if hi == lo + 1 {
        let culprit = chain[hi].clone();
        let parent = chain[lo].clone();
        let summary = format!(
            "First bad commit is {} (parent {}) found in {} step(s) across {} commits.",
            &culprit[..culprit.len().min(12)],
            &parent[..parent.len().min(12)],
            steps.len(),
            chain.len()
        );
        update_run_progress(
            &state.db,
            run_id,
            "found",
            &steps,
            Some(&culprit),
            Some(&parent),
            Some(&summary),
            Some(now),
        )
        .await;
    } else {
        let summary = format!(
            "Narrowed to range {}..{} ({} candidate commits remaining; {} skipped).",
            &chain[lo][..chain[lo].len().min(12)],
            &chain[hi][..chain[hi].len().min(12)],
            hi - lo,
            skipped.len()
        );
        update_run_progress(
            &state.db,
            run_id,
            "not_found",
            &steps,
            Some(&chain[hi]),
            Some(&chain[lo]),
            Some(&summary),
            Some(now),
        )
        .await;
    }
}

#[derive(FromQueryResult)]
struct BisectRow {
    id: i64,
    good_commit: String,
    bad_commit: String,
    predicate_kind: String,
    predicate_value: String,
    status: String,
    total_commits: i64,
    max_steps: i64,
    steps_json: String,
    culprit_commit: Option<String>,
    culprit_parent: Option<String>,
    summary: Option<String>,
    created_at: i64,
    finished_at: Option<i64>,
}

impl BisectRow {
    fn into_view(self, project_path: String) -> BisectRunView {
        let steps: Vec<StoredBisectStep> =
            serde_json::from_str(&self.steps_json).unwrap_or_default();
        BisectRunView {
            id: self.id,
            project_path,
            good_commit: self.good_commit,
            bad_commit: self.bad_commit,
            predicate_kind: BisectPredicateKind::parse(&self.predicate_kind),
            predicate_value: self.predicate_value,
            status: self.status,
            total_commits: self.total_commits as i32,
            max_steps: self.max_steps as i32,
            steps: steps.into_iter().map(BisectStepView::from).collect(),
            culprit_commit: self.culprit_commit,
            culprit_parent: self.culprit_parent,
            summary: self.summary,
            created_at: DateTime::from_timestamp_millis(self.created_at).unwrap_or_else(Utc::now),
            finished_at: self.finished_at.and_then(DateTime::from_timestamp_millis),
        }
    }
}

/// Starts a new bisect run and spawns its background search task.
pub(crate) async fn start_bisect_inner(
    state: &AppState,
    caller: &user::Model,
    project_path: &ProjectPath,
    req: StartBisectRequest,
) -> ApiResult<BisectRunView> {
    let project_row = access::readable(&state.db, &caller.id, project_path.as_str()).await?;
    let chain = resolve_linear_chain(state, project_path, &req.good_rev, &req.bad_rev).await?;
    let good_commit = chain[0].clone();
    let bad_commit = chain[chain.len() - 1].clone();
    let max_steps = req
        .max_steps
        .unwrap_or(MAX_BISECT_STEPS)
        .clamp(1, MAX_BISECT_STEPS);
    let predicate_value = req
        .predicate_value
        .trim()
        .chars()
        .take(128)
        .collect::<String>();
    let now = now_millis();

    let res = state
        .db
        .execute_raw(statement(
            "INSERT INTO ci_bisect_runs
                 (project_id, created_by_user_id, good_commit, bad_commit,
                  predicate_kind, predicate_value, status, total_commits, max_steps,
                  steps_json, created_at)
             VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?, '[]', ?)",
            [
                project_row.id.as_str().into(),
                caller.id.as_str().into(),
                good_commit.as_str().into(),
                bad_commit.as_str().into(),
                req.predicate_kind.as_str().into(),
                predicate_value.as_str().into(),
                (chain.len() as i64).into(),
                i64::from(max_steps).into(),
                now.into(),
            ],
        ))
        .await?;
    let run_id = res.last_insert_id() as i64;

    let state_bg = state.clone();
    let pid_bg = project_row.id.clone();
    let path_bg = project_path.clone();
    let kind_bg = req.predicate_kind;
    let val_bg = predicate_value.clone();
    tokio::spawn(async move {
        run_bisect_job(
            state_bg, run_id, pid_bg, path_bg, chain, kind_bg, val_bg, max_steps,
        )
        .await;
    });

    get_bisect_run_inner(state, &project_row.id, project_path, run_id).await
}

pub(crate) async fn list_bisect_runs_inner(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    limit: i64,
) -> ApiResult<Vec<BisectRunView>> {
    let rows = BisectRow::find_by_statement(statement(
        "SELECT id, good_commit, bad_commit, predicate_kind, predicate_value, status,
                total_commits, max_steps, steps_json, culprit_commit, culprit_parent,
                summary, created_at, finished_at
         FROM ci_bisect_runs
         WHERE project_id = ?
         ORDER BY id DESC LIMIT ?",
        [project_id.as_str().into(), limit.clamp(1, 50).into()],
    ))
    .all(&state.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| r.into_view(project_path.as_str().to_owned()))
        .collect())
}

pub(crate) async fn get_bisect_run_inner(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let row = BisectRow::find_by_statement(statement(
        "SELECT id, good_commit, bad_commit, predicate_kind, predicate_value, status,
                total_commits, max_steps, steps_json, culprit_commit, culprit_parent,
                summary, created_at, finished_at
         FROM ci_bisect_runs
         WHERE id = ? AND project_id = ?",
        [run_id.into(), project_id.as_str().into()],
    ))
    .one(&state.db)
    .await?
    .ok_or_else(|| {
        ApiError::not_found(
            "bisect_not_found",
            format!("bisect run #{run_id} not found"),
        )
    })?;
    Ok(row.into_view(project_path.as_str().to_owned()))
}

pub(crate) async fn cancel_bisect_run_inner(
    state: &AppState,
    project_id: &ProjectId,
    project_path: &ProjectPath,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    state
        .db
        .execute_raw(statement(
            "UPDATE ci_bisect_runs
             SET status = 'cancelled', finished_at = COALESCE(finished_at, ?)
             WHERE id = ? AND project_id = ? AND status IN ('queued', 'running')",
            [
                now_millis().into(),
                run_id.into(),
                project_id.as_str().into(),
            ],
        ))
        .await?;
    get_bisect_run_inner(state, project_id, project_path, run_id).await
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
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    list_bisect_runs_inner(state, &project_row.id, &project_path, 10).await
}

/// Reads a single bisect run's status and probed steps.
#[treat::rpc(browser)]
pub async fn get_bisect_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    get_bisect_run_inner(state, &project_row.id, &project_path, run_id).await
}

/// Cancels an active bisect run.
#[treat::rpc(browser)]
pub async fn cancel_bisect_run(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    run_id: i64,
) -> ApiResult<BisectRunView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    cancel_bisect_run_inner(state, &project_row.id, &project_path, run_id).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;

    #[tokio::test]
    async fn bisect_pinpoints_first_failing_commit_using_cached_jobs() {
        let f = ProjectFixture::new("alice/bisect-demo").await;
        let project_id = rows::project_id(&*f.project().await);
        let project_path = ProjectPath::parse("alice/bisect-demo").unwrap();

        // Push a linear chain of 6 commits: c0..c5.
        let mut objs = Objects::new();
        let c0 = objs.commit_files(1, &[], "c0", &[("v", "0")]);
        let c1 = objs.commit_files(2, &[&c0], "c1", &[("v", "1")]);
        let c2 = objs.commit_files(3, &[&c1], "c2", &[("v", "2")]);
        let c3 = objs.commit_files(4, &[&c2], "c3", &[("v", "3")]);
        let c4 = objs.commit_files(5, &[&c3], "c4", &[("v", "4")]);
        let c5 = objs.commit_files(6, &[&c4], "c5", &[("v", "5")]);
        let req = crate::tests::push_request(objs.finish(), vec![update("main", None, Some(&c5))]);
        let reply = crate::tests::send_as(
            &f.app,
            "POST",
            &format!("{}/push", crate::tests::project_uri("alice/bisect-demo")),
            Some(&f.alice.bearer()),
            prost::Message::encode_to_vec(&req),
        )
        .await;
        assert_eq!(reply.status, treat::axum::http::StatusCode::OK);

        let commits = [c0, c1, c2, c3, c4, c5]
            .into_iter()
            .map(hex::encode)
            .collect::<Vec<_>>();

        // Seed cached sandbox_jobs: c0..c2 passed, c3..c5 failed (so c3 is the exact culprit!).
        for (idx, commit) in commits.iter().enumerate() {
            let status = if idx < 3 { "passed" } else { "failed" };
            f.state
                .db
                .execute_raw(statement(
                    "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, target_system)
                     VALUES (?, 'trunk', ?, ?, ?, 'x86_64-linux')",
                    [
                        project_id.as_str().into(),
                        format!("bisect-seed-{idx}").into(),
                        commit.as_str().into(),
                        status.into(),
                    ],
                ))
                .await
                .unwrap();
        }

        let started = start_bisect_inner(
            &f.state,
            &f.alice.user,
            &project_path,
            StartBisectRequest {
                good_rev: commits[0].clone(),
                bad_rev: commits[5].clone(),
                predicate_kind: BisectPredicateKind::Check,
                predicate_value: String::new(),
                max_steps: Some(10),
            },
        )
        .await
        .unwrap();

        // Wait briefly for the background bisect task to finish (uses cached rows only).
        let mut final_view = started;
        for _ in 0..50 {
            if matches!(final_view.status.as_str(), "found" | "not_found" | "failed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            final_view = get_bisect_run_inner(&f.state, &project_id, &project_path, final_view.id)
                .await
                .unwrap();
        }

        assert_eq!(final_view.status, "found");
        assert_eq!(
            final_view.culprit_commit.as_deref(),
            Some(commits[3].as_str())
        );
        assert_eq!(
            final_view.culprit_parent.as_deref(),
            Some(commits[2].as_str())
        );
        assert!(final_view.steps.len() <= 3);
        assert!(final_view.steps.iter().all(|s| s.reused_cache));
    }
}
