//! Scheduled trunk reproducibility checks (`agent-docs/nix-forge-plan.md` §10).
//!
//! Off by default, trunk only. Projects opt in via the shared `ci_schedules` table
//! (`kind = 'reproducibility'`) specifying which outputs to rebuild (default `packages`) and a
//! UTC schedule. A derivation is built again and every output compared with the first build. Of
//! outputs that differ, Shelter keeps both NARs for 7 days and lists the files that differ.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use chrono::{DateTime, Utc};
use sea_orm::{ConnectionTrait as _, DatabaseConnection, DbErr, FromQueryResult};
use sha2::Digest as _;
use shelter_proto::runner::{ReproOutcome, ReproOutput, ReproStatus};
use treat::extract::Extract;

use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::ci_schedules::{self, ScheduleWhen};
use crate::server::ci_shelter_pins::{OutputAudience, require_ci_output};
use crate::server::error::{ApiError, ApiResult};
use crate::server::project_data::ProjectFiles;
use crate::server::projects::can_maintain;
use crate::server::query::statement;
use crate::server::storage::now_millis;
use crate::server::typeid::{ProjectId, UserId};

/// Retained NAR lifetime on reproducibility mismatch (7 days).
pub const REPRO_NAR_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// The NARs a project may keep. The oldest go first.
const MAX_PROJECT_NAR_BYTES: i64 = 2 << 30;

/// How often expired NARs are deleted.
const PURGE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The differing files a result lists.
const MAX_DIFF_FILES: usize = 500;

/// How much of a rebuild's log is kept.
const MAX_REBUILD_LOG_BYTES: usize = 16 << 10;

/// The flake output kinds whose derivations can be rebuilt.
const OUTPUT_KINDS: &[&str] = &[
    "packages",
    "checks",
    "devShells",
    "nixosConfigurations",
    "homeConfigurations",
];

/// One differing file path between the original output NAR and the rebuilt NAR.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproDiffFile {
    /// Within the output, after `NAME:` for an output other than `out`.
    pub path: String,
    /// `"added"`, `"removed"`, or `"modified"`.
    pub kind: String,
    pub original_size: Option<i64>,
    pub check_size: Option<i64>,
}

/// One output of a rebuilt derivation.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproOutputView {
    /// Such as `out` or `dev`.
    pub name: String,
    pub store_path: String,
    pub reproducible: bool,
    /// The NARs of both builds, while they are kept.
    pub original_nar_url: Option<String>,
    pub rebuilt_nar_url: Option<String>,
}

/// Latest reproducibility result for one flake output.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReproResultView {
    pub id: i64,
    pub commit_id: String,
    pub system: String,
    /// The flake output kind, such as `packages`.
    pub output_kind: String,
    pub output_name: String,
    /// None with `output_hidden`, as with `store_path`.
    pub drv_path: Option<String>,
    pub store_path: Option<String>,
    /// `"reproducible"`, `"differs"`, or `"failed"`.
    pub status: String,
    pub outputs: Vec<ReproOutputView>,
    pub diff_files: Vec<ReproDiffFile>,
    /// Whether more files differ than `diff_files` has.
    pub diff_truncated: bool,
    /// The end of the build log of a rebuild that failed.
    pub log: Option<String>,
    pub checked_at: DateTime<Utc>,
    /// Why the viewer sees only the status.
    pub output_hidden: Option<String>,
}

/// Combined view for a project's Reproducibility settings & latest results.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectReproducibilityView {
    pub enabled: bool,
    pub outputs_selector: String,
    pub hour_utc: i32,
    pub day_of_week: Option<i32>,
    pub next_run_at: Option<DateTime<Utc>>,
    pub last_run_at: Option<DateTime<Utc>>,
    pub last_status: Option<String>,
    pub results: Vec<ReproResultView>,
}

#[treat::schema]
#[derive(Clone, Debug)]
pub struct UpdateReproducibilityConfig {
    pub enabled: bool,
    pub outputs_selector: String,
    pub hour_utc: i32,
    pub day_of_week: Option<i32>,
}

/// Creates the `shelter_reproducibility_results` table if it does not exist.
pub async fn sync_schema(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "CREATE TABLE IF NOT EXISTS shelter_reproducibility_results (
             id INTEGER PRIMARY KEY,
             project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
             commit_id TEXT NOT NULL,
             system TEXT NOT NULL,
             output_name TEXT NOT NULL,
             drv_path TEXT NOT NULL,
             store_path TEXT,
             status TEXT NOT NULL CHECK (status IN ('reproducible', 'differs', 'failed')),
             diff_files_json TEXT,
             orig_nar_path TEXT,
             check_nar_path TEXT,
             log TEXT,
             checked_at INTEGER NOT NULL,
             expires_at INTEGER NOT NULL
         )",
        [],
    ))
    .await?;
    let present: Vec<String> = db
        .query_all_raw(statement(
            "SELECT name FROM pragma_table_info('shelter_reproducibility_results')",
            [],
        ))
        .await?
        .into_iter()
        .map(|row| row.try_get_by_index(0))
        .collect::<Result<_, DbErr>>()?;
    for (column, ddl) in [
        ("output_kind", "TEXT NOT NULL DEFAULT 'packages'"),
        // `ReproOutput`s of every output of the derivation.
        ("outputs_json", "TEXT"),
        ("diff_truncated", "INTEGER NOT NULL DEFAULT 0"),
        // Of the files in the result's directory below `ProjectFiles::ReproNars`.
        ("nar_bytes", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !present.iter().any(|name| name == column) {
            db.execute_raw(statement(
                &format!("ALTER TABLE shelter_reproducibility_results ADD COLUMN {column} {ddl}"),
                [],
            ))
            .await?;
        }
    }
    db.execute_raw(statement(
        "CREATE INDEX IF NOT EXISTS shelter_repro_project_output
         ON shelter_reproducibility_results (project_id, system, output_name, id)",
        [],
    ))
    .await?;
    Ok(())
}

/// The directory with the NARs of the result `id`, named by [`nar_file`].
fn result_dir(data_dir: &Path, project: &ProjectId, id: i64) -> PathBuf {
    ProjectFiles::ReproNars
        .dir(data_dir, project)
        .join(id.to_string())
}

fn nar_file(index: usize, rebuilt: bool) -> String {
    format!("{index}.{}", if rebuilt { "rebuilt" } else { "original" })
}

/// The flake outputs that one rebuilt derivation is.
pub(crate) struct Rebuilt<'a> {
    pub project: &'a ProjectId,
    pub commit: &'a str,
    pub system: &'a str,
    /// The flake output kind, such as `packages`.
    pub kind: &'a str,
    pub names: &'a [String],
}

/// Records what a rebuild gave, for each flake output the derivation is, and gives its result. `nars` is a
/// directory with the NARs of differing outputs, named by [`ReproOutput::nar_name`]. They are moved out
/// of it.
pub(crate) async fn record(
    state: &AppState,
    rebuilt: &Rebuilt<'_>,
    outcome: &ReproOutcome,
    nars: Option<&Path>,
) -> anyhow::Result<ReproStatus> {
    let differs = |output: &ReproOutput| output.original_hash != output.rebuilt_hash;
    // The hashes decide, not what a runner makes of them.
    let (result, status) = match outcome.status {
        ReproStatus::Failed => (ReproStatus::Failed, "failed"),
        _ if outcome.outputs.is_empty() => (ReproStatus::Failed, "failed"),
        _ if outcome.outputs.iter().any(differs) => (ReproStatus::Differs, "differs"),
        _ => (ReproStatus::Reproducible, "reproducible"),
    };
    let mut outputs = outcome.outputs.clone();
    let mut files = Vec::new();
    for (index, output) in outputs.iter_mut().enumerate() {
        let both = [false, true].map(|rebuilt| {
            let name = ReproOutput::nar_name(&outcome.derivation, index, rebuilt)?;
            Some(nars?.join(name)).filter(|path| path.is_file())
        });
        let [Some(original), Some(rebuilt)] = both else {
            output.has_nars = false;
            continue;
        };
        output.has_nars = differs(output);
        if output.has_nars {
            files.push((index, output.name.clone(), original, rebuilt));
        }
    }

    let (files, diff, truncated, bytes) = tokio::task::spawn_blocking(move || {
        let mut diff = Vec::new();
        let mut bytes = 0;
        for (_, name, original, rebuilt) in &files {
            for path in [original, rebuilt] {
                bytes += path.metadata()?.len();
            }
            let open = |path: &PathBuf| std::fs::File::open(path).map(BufReader::new);
            // A guest wrote the NARs, so they may be anything.
            match diff_nars(open(original)?, open(rebuilt)?) {
                Ok(found) => diff.extend(found.into_iter().map(|mut file| {
                    if name != "out" {
                        file.path = format!("{name}:{}", file.path);
                    }
                    file
                })),
                Err(error) => {
                    tracing::warn!("could not compare the NARs of a rebuild: {error:#}");
                }
            }
        }
        let truncated = diff.len() > MAX_DIFF_FILES;
        diff.truncate(MAX_DIFF_FILES);
        anyhow::Ok((files, diff, truncated, i64::try_from(bytes)?))
    })
    .await??;

    let main = outputs.iter().find(|output| output.name == "out");
    let store_path = main.or(outputs.first()).map(|output| &*output.store_path);
    let mut log = outcome.log.as_str();
    if log.len() > MAX_REBUILD_LOG_BYTES {
        log = &log[log.ceil_char_boundary(log.len() - MAX_REBUILD_LOG_BYTES)..];
    }
    let now = now_millis();
    for name in rebuilt.names {
        let id: i64 = state
            .db
            .query_one_raw(statement(
                "INSERT INTO shelter_reproducibility_results
                     (project_id, commit_id, system, output_kind, output_name, drv_path, store_path,
                      status, outputs_json, diff_files_json, diff_truncated, nar_bytes, log,
                      checked_at, expires_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
                [
                    rebuilt.project.as_str().into(),
                    rebuilt.commit.into(),
                    rebuilt.system.into(),
                    rebuilt.kind.into(),
                    name.as_str().into(),
                    outcome.derivation.as_str().into(),
                    store_path.into(),
                    status.into(),
                    serde_json::to_string(&outputs)?.into(),
                    serde_json::to_string(&diff)?.into(),
                    truncated.into(),
                    bytes.into(),
                    log.into(),
                    now.into(),
                    now.saturating_add(REPRO_NAR_TTL_MS).into(),
                ],
            ))
            .await?
            .context("the result has no ID")?
            .try_get_by_index(0)?;
        if files.is_empty() {
            continue;
        }
        let dir = result_dir(&state.data_dir, rebuilt.project, id);
        tokio::fs::create_dir_all(&dir).await?;
        for (index, _, original, rebuilt) in &files {
            for (from, rebuilt) in [(original, false), (rebuilt, true)] {
                keep(from, &dir.join(nar_file(*index, rebuilt))).await?;
            }
        }
    }
    for (_, _, original, rebuilt) in &files {
        for path in [original, rebuilt] {
            tokio::fs::remove_file(path).await?;
        }
    }
    remove_old_results(&state.db, rebuilt.project).await?;
    purge(state, now).await?;
    Ok(result)
}

/// Removes the results of `project` that nothing shows any more: a page shows the newest one of each output,
/// and a release those of its commit. One whose NARs are still there goes once they have expired.
async fn remove_old_results(db: &DatabaseConnection, project: &ProjectId) -> Result<(), DbErr> {
    db.execute_raw(statement(
        "DELETE FROM shelter_reproducibility_results AS old
         WHERE project_id = ?1 AND nar_bytes = 0
             AND id < (SELECT max(id) FROM shelter_reproducibility_results new
                       WHERE new.project_id = ?1 AND new.system = old.system
                           AND new.output_kind = old.output_kind AND new.output_name = old.output_name)
             AND commit_id NOT IN (SELECT commit_id FROM releases
                                   WHERE project_id = ?1 AND commit_id IS NOT NULL)",
        [project.as_str().into()],
    ))
    .await?;
    Ok(())
}

/// Makes `to` a second name of the file `from`, or a copy on another file system.
async fn keep(from: &Path, to: &Path) -> std::io::Result<()> {
    match tokio::fs::hard_link(from, to).await {
        Err(error) if error.kind() == std::io::ErrorKind::CrossesDevices => {
            tokio::fs::copy(from, to).await.map(drop)
        }
        linked => linked,
    }
}

/// Deletes the NARs of results that expired by `now`, and the oldest ones of projects that keep more
/// than [`MAX_PROJECT_NAR_BYTES`]. Gives of how many results.
pub(crate) async fn purge(state: &AppState, now: i64) -> anyhow::Result<usize> {
    #[derive(FromQueryResult)]
    struct Row {
        id: i64,
        project_id: ProjectId,
        // Where older servers kept each NAR.
        orig_nar_path: Option<String>,
        check_nar_path: Option<String>,
    }
    let rows = Row::find_by_statement(statement(
        "SELECT id, project_id, orig_nar_path, check_nar_path FROM (
             SELECT id, project_id, orig_nar_path, check_nar_path, expires_at,
                    sum(nar_bytes) OVER (PARTITION BY project_id ORDER BY id DESC) AS total
             FROM shelter_reproducibility_results
             WHERE nar_bytes > 0 OR orig_nar_path IS NOT NULL OR check_nar_path IS NOT NULL
         ) WHERE expires_at <= ? OR total > ?",
        [now.into(), MAX_PROJECT_NAR_BYTES.into()],
    ))
    .all(&state.db)
    .await?;
    let mut purged = 0;
    for row in &rows {
        let purge = async {
            let gone = |result: std::io::Result<()>| match result {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
                _ => Ok(()),
            };
            let dir = result_dir(&state.data_dir, &row.project_id, row.id);
            gone(tokio::fs::remove_dir_all(&dir).await)
                .with_context(|| format!("could not delete {}", dir.display()))?;
            for path in [&row.orig_nar_path, &row.check_nar_path]
                .into_iter()
                .flatten()
            {
                gone(tokio::fs::remove_file(path).await)
                    .with_context(|| format!("could not delete {path}"))?;
            }
            state
                .db
                .execute_raw(statement(
                    "UPDATE shelter_reproducibility_results
                     SET nar_bytes = 0, orig_nar_path = NULL, check_nar_path = NULL WHERE id = ?",
                    [row.id.into()],
                ))
                .await?;
            remove_old_results(&state.db, &row.project_id).await?;
            anyhow::Ok(())
        };
        match purge.await {
            Ok(()) => purged += 1,
            // The next time tries again. The others must not wait for it.
            Err(error) => tracing::warn!(
                project = row.project_id.as_str(),
                "could not delete the NARs of a rebuild: {error:#}"
            ),
        }
    }
    Ok(purged)
}

/// Deletes expired NARs every hour.
pub(crate) fn spawn_janitor(state: AppState) {
    state.background.clone().every(PURGE_INTERVAL, move || {
        let state = state.clone();
        async move {
            if let Err(error) = purge(&state, now_millis()).await {
                tracing::warn!("could not delete expired reproducibility NARs: {error:#}");
            }
        }
    });
}

/// When each output of `kind` for `system` was last rebuilt, by its name.
pub(crate) async fn last_checks(
    db: &DatabaseConnection,
    project: &ProjectId,
    system: &str,
    kind: &str,
) -> Result<BTreeMap<String, i64>, DbErr> {
    db.query_all_raw(statement(
        "SELECT output_name, max(checked_at) FROM shelter_reproducibility_results
         WHERE project_id = ? AND system = ? AND output_kind = ? GROUP BY output_name",
        [project.as_str().into(), system.into(), kind.into()],
    ))
    .await?
    .into_iter()
    .map(|row| Ok((row.try_get_by_index(0)?, row.try_get_by_index(1)?)))
    .collect()
}

/// A kept NAR of the result `id`: that of output number `index` of the first build, or the `rebuilt` one.
pub(crate) async fn open_nar(
    state: &AppState,
    viewer: &UserId,
    project: &ProjectId,
    id: i64,
    index: usize,
    rebuilt: bool,
) -> ApiResult<tokio::fs::File> {
    let missing = || ApiError::not_found("nar_not_found", "This NAR is not kept any more");
    let commit: String = state
        .db
        .query_one_raw(statement(
            "SELECT commit_id FROM shelter_reproducibility_results
             WHERE id = ? AND project_id = ? AND nar_bytes > 0",
            [id.into(), project.as_str().into()],
        ))
        .await?
        .ok_or_else(missing)?
        .try_get_by_index(0)?;
    require_ci_output(state, Some(viewer), project, &commit).await?;
    let path = result_dir(&state.data_dir, project, id).join(nar_file(index, rebuilt));
    match tokio::fs::File::open(path).await {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(missing()),
        Err(error) => Err(ApiError::internal(error)),
    }
}

/// The kinds and names of the outputs that trunk has now, for each system on which it was evaluated.
async fn trunk_outputs(
    db: &DatabaseConnection,
    project: &ProjectId,
) -> Result<BTreeMap<String, HashSet<(String, String)>>, DbErr> {
    let rows = db
        .query_all_raw(statement(
            "SELECT job.target_system, output.value ->> '$.kind', output.value ->> '$.name'
             FROM sandbox_jobs job LEFT JOIN json_each(job.manifest, '$.outputs') output
                 ON output.value ->> '$.system' = job.target_system
             WHERE job.id IN (SELECT max(id) FROM sandbox_jobs
                              WHERE project_id = ? AND kind = 'trunk' AND manifest IS NOT NULL
                              GROUP BY target_system)",
            [project.as_str().into()],
        ))
        .await?;
    let mut outputs: BTreeMap<String, HashSet<(String, String)>> = BTreeMap::new();
    for row in rows {
        let names = outputs.entry(row.try_get_by_index(0)?).or_default();
        if let (Some(kind), Some(name)) = (row.try_get_by_index(1)?, row.try_get_by_index(2)?) {
            names.insert((kind, name));
        }
    }
    Ok(outputs)
}

pub(crate) async fn get_reproducibility_inner(
    state: &AppState,
    viewer: &UserId,
    project_id: &ProjectId,
    project_path: &str,
) -> ApiResult<ProjectReproducibilityView> {
    let db = &state.db;
    #[derive(FromQueryResult)]
    struct SchedRow {
        target_name: String,
        when_json: String,
        enabled: i64,
        next_run_at: Option<i64>,
        last_run_at: Option<i64>,
        last_status: Option<String>,
    }
    let sched = SchedRow::find_by_statement(statement(
        "SELECT target_name, when_json, enabled, next_run_at, last_run_at, last_status
         FROM ci_schedules WHERE project_id = ? AND kind = 'reproducibility' ORDER BY id DESC LIMIT 1",
        [project_id.as_str().into()],
    ))
    .one(db)
    .await?;

    let (enabled, outputs_selector, hour_utc, day_of_week, next_run_at, last_run_at, last_status) =
        if let Some(s) = sched {
            let when: ScheduleWhen = serde_json::from_str(&s.when_json).unwrap_or_default();
            let hr = when
                .hour
                .as_ref()
                .and_then(|v| v.first().copied())
                .map(i32::from)
                .unwrap_or(3);
            let dow = when
                .day_of_week
                .as_ref()
                .and_then(|v| v.first().copied())
                .map(i32::from);
            (
                s.enabled != 0,
                s.target_name,
                hr,
                dow,
                s.next_run_at.and_then(DateTime::from_timestamp_millis),
                s.last_run_at.and_then(DateTime::from_timestamp_millis),
                s.last_status,
            )
        } else {
            (false, "packages".to_owned(), 3, Some(0), None, None, None)
        };

    #[derive(FromQueryResult)]
    struct ResRow {
        id: i64,
        commit_id: String,
        system: String,
        output_kind: String,
        output_name: String,
        drv_path: String,
        store_path: Option<String>,
        status: String,
        outputs_json: Option<String>,
        diff_files_json: Option<String>,
        diff_truncated: bool,
        nar_bytes: i64,
        log: Option<String>,
        checked_at: i64,
    }
    // Latest result per `(system, output_kind, output_name)`
    let rows = ResRow::find_by_statement(statement(
        "SELECT id, commit_id, system, output_kind, output_name, drv_path, store_path, status,
                outputs_json, diff_files_json, diff_truncated, nar_bytes,
                CASE status WHEN 'failed' THEN log END AS log, checked_at
         FROM shelter_reproducibility_results
         WHERE id IN (SELECT max(id) FROM shelter_reproducibility_results
                      WHERE project_id = ? GROUP BY system, output_kind, output_name)
         ORDER BY system, output_kind, output_name",
        [project_id.as_str().into()],
    ))
    .all(db)
    .await?;
    let trunk = trunk_outputs(db, project_id).await?;

    let mut refusals: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut results = Vec::with_capacity(rows.len());
    for row in rows {
        // An output that trunk no longer has is never rebuilt again.
        if let Some(outputs) = trunk.get(&row.system)
            && !outputs.contains(&(row.output_kind.clone(), row.output_name.clone()))
        {
            continue;
        }
        let output_hidden = match refusals.get(&row.commit_id) {
            Some(refusal) => refusal.clone(),
            None => {
                let audience = OutputAudience::of(state, project_id, &row.commit_id).await?;
                let refusal = audience.refusal(db, Some(viewer)).await?;
                refusals.insert(row.commit_id.clone(), refusal.clone());
                refusal
            }
        };
        let visible = output_hidden.is_none();
        let outputs: Vec<ReproOutput> = match row.outputs_json.as_deref().filter(|_| visible) {
            Some(json) => serde_json::from_str(json).map_err(ApiError::internal)?,
            None => Vec::new(),
        };
        let diff_files = match row.diff_files_json.as_deref().filter(|_| visible) {
            Some(json) => serde_json::from_str(json).map_err(ApiError::internal)?,
            None => Vec::new(),
        };
        let nar_url = |index: usize, output: &ReproOutput, build: &str| {
            (output.has_nars && row.nar_bytes > 0).then(|| {
                format!(
                    "/api/v1/projects/{project_path}/reproducibility/{}/nars/{index}/{build}",
                    row.id
                )
            })
        };
        results.push(ReproResultView {
            outputs: outputs
                .iter()
                .enumerate()
                .map(|(index, output)| ReproOutputView {
                    name: output.name.clone(),
                    store_path: output.store_path.clone(),
                    reproducible: output.original_hash == output.rebuilt_hash,
                    original_nar_url: nar_url(index, output, "original"),
                    rebuilt_nar_url: nar_url(index, output, "rebuilt"),
                })
                .collect(),
            id: row.id,
            commit_id: row.commit_id,
            system: row.system,
            output_kind: row.output_kind,
            output_name: row.output_name,
            drv_path: Some(row.drv_path).filter(|_| visible),
            store_path: row.store_path.filter(|_| visible),
            status: row.status,
            diff_files,
            diff_truncated: row.diff_truncated,
            log: row.log.filter(|_| visible),
            checked_at: DateTime::from_timestamp_millis(row.checked_at)
                .ok_or_else(|| ApiError::internal("a reproducibility result has a bad time"))?,
            output_hidden,
        });
    }

    Ok(ProjectReproducibilityView {
        enabled,
        outputs_selector,
        hour_utc,
        day_of_week,
        next_run_at,
        last_run_at,
        last_status,
        results,
    })
}

/// Reads a project's reproducibility schedule and latest per-output rebuild results.
#[treat::rpc(browser)]
pub async fn project_reproducibility(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<ProjectReproducibilityView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    get_reproducibility_inner(state, &viewer.user().id, &project_row.id, &project_row.path).await
}

/// Updates a project's opt-in trunk reproducibility schedule (maintainers only).
#[treat::rpc(browser)]
pub async fn update_reproducibility_schedule(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    input: UpdateReproducibilityConfig,
) -> ApiResult<ProjectReproducibilityView> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project_row = access::readable(&state.db, &viewer.user().id, project_path.as_str()).await?;
    if !can_maintain(&state.db, &project_row.id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can configure reproducibility checks",
        ));
    }
    let selector = input.outputs_selector.trim();
    if !OUTPUT_KINDS.contains(&selector) {
        return Err(ApiError::bad_request(
            "bad_selector",
            format!(
                "Choose one of these flake outputs: {}",
                OUTPUT_KINDS.join(", ")
            ),
        ));
    }
    let hour = u8::try_from(input.hour_utc.clamp(0, 23)).unwrap_or(3);
    let dow = input
        .day_of_week
        .map(|d| vec![u8::try_from(d.clamp(0, 6)).unwrap_or(0)]);
    let when = ScheduleWhen {
        minute: Some(vec![0]),
        hour: Some(vec![hour]),
        day_of_week: dow,
        day_of_month: None,
    };

    // Keep one reproducibility schedule row per project.
    state
        .db
        .execute_raw(statement(
            "DELETE FROM ci_schedules WHERE project_id = ? AND kind = 'reproducibility' AND target_name <> ?",
            [project_row.id.as_str().into(), selector.into()],
        ))
        .await?;
    ci_schedules::upsert_schedule(
        &state.db,
        &project_row.id,
        "reproducibility",
        selector,
        &when,
        input.enabled,
        now_millis(),
    )
    .await?;

    get_reproducibility_inner(state, &viewer.user().id, &project_row.id, &project_row.path).await
}

// ---------------------------------------------------------------------------
// Comparing Nix archives (NARs) file by file
// ---------------------------------------------------------------------------

/// Limits on what a guest may make this process hold. Real packages stay far below them.
const MAX_NAR_ENTRIES: usize = 500_000;
const MAX_NAR_DEPTH: usize = 256;
const MAX_NAR_PATH_BYTES: usize = 64 << 20;
/// Nix allows no longer names either. Tokens of the format are shorter.
const MAX_NAR_NAME: u64 = 255;
const MAX_NAR_TARGET: u64 = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
struct NarEntryMeta {
    kind: &'static str,
    executable: bool,
    size: u64,
    digest: [u8; 32],
}

/// Reads a NAR front to back, holding one entry at a time.
struct NarReader<R> {
    input: R,
}

impl<R: Read> NarReader<R> {
    fn length(&mut self) -> anyhow::Result<u64> {
        let mut bytes = [0; 8];
        self.input.read_exact(&mut bytes).context("truncated NAR")?;
        Ok(u64::from_le_bytes(bytes))
    }

    /// The zero bytes after `len` bytes, up to a multiple of 8.
    fn padding(&mut self, len: u64) -> anyhow::Result<()> {
        let mut bytes = [0; 8];
        let padding = &mut bytes[..len.wrapping_neg() as usize % 8];
        self.input.read_exact(padding).context("truncated NAR")?;
        ensure!(padding.iter().all(|byte| *byte == 0), "bad NAR padding");
        Ok(())
    }

    fn bytes(&mut self, max: u64) -> anyhow::Result<Vec<u8>> {
        let len = self.length()?;
        ensure!(len <= max, "a NAR string has {len} bytes");
        let mut bytes = vec![0; usize::try_from(len)?];
        self.input.read_exact(&mut bytes).context("truncated NAR")?;
        self.padding(len)?;
        Ok(bytes)
    }

    fn token(&mut self) -> anyhow::Result<Vec<u8>> {
        self.bytes(MAX_NAR_NAME)
    }

    fn expect(&mut self, expected: &str) -> anyhow::Result<()> {
        let token = self.token()?;
        ensure!(
            token == expected.as_bytes(),
            "expected {expected:?} in a NAR"
        );
        Ok(())
    }

    /// The size and the hash of a file's contents.
    fn contents(&mut self) -> anyhow::Result<(u64, [u8; 32])> {
        let len = self.length()?;
        let mut hash = sha2::Sha256::new();
        let mut buffer = vec![0; 64 << 10];
        let mut left = len;
        while left > 0 {
            let part = usize::try_from(left).map_or(buffer.len(), |left| left.min(buffer.len()));
            let part = &mut buffer[..part];
            self.input.read_exact(part).context("truncated NAR")?;
            hash.update(&*part);
            left -= part.len() as u64;
        }
        self.padding(len)?;
        Ok((len, hash.finalize().into()))
    }

    /// Every file, symlink and empty directory by its path; the archive itself is `.` when it is one.
    fn entries(mut self) -> anyhow::Result<BTreeMap<String, NarEntryMeta>> {
        self.expect("nix-archive-1")?;
        let mut found = BTreeMap::new();
        let mut path_bytes = 0;
        let mut directories = 0usize;
        // The open directories: each with its path and the last name in it.
        let mut open: Vec<(String, Vec<u8>)> = Vec::new();
        let mut path = String::new();
        loop {
            self.expect("(")?;
            self.expect("type")?;
            let kind = self.token()?;
            let meta = match &*kind {
                b"regular" => {
                    let mut token = self.token()?;
                    let executable = token == b"executable";
                    if executable {
                        self.expect("")?;
                        token = self.token()?;
                    }
                    ensure!(token == b"contents", "a NAR file has no contents");
                    let (size, digest) = self.contents()?;
                    Some(NarEntryMeta {
                        kind: "regular",
                        executable,
                        size,
                        digest,
                    })
                }
                b"symlink" => {
                    self.expect("target")?;
                    let target = self.bytes(MAX_NAR_TARGET)?;
                    Some(NarEntryMeta {
                        kind: "symlink",
                        executable: false,
                        size: target.len() as u64,
                        digest: sha2::Sha256::digest(&target).into(),
                    })
                }
                b"directory" => {
                    directories += 1;
                    open.push((std::mem::take(&mut path), Vec::new()));
                    ensure!(open.len() <= MAX_NAR_DEPTH, "a NAR is nested too deeply");
                    None
                }
                _ => bail!("unknown kind of NAR entry"),
            };
            if let Some(meta) = meta {
                self.expect(")")?;
                if open.is_empty() {
                    path = ".".into();
                } else {
                    self.expect(")")?;
                }
                path_bytes += path.len();
                found.insert(std::mem::take(&mut path), meta);
            }
            ensure!(
                found.len() + directories <= MAX_NAR_ENTRIES && path_bytes <= MAX_NAR_PATH_BYTES,
                "a NAR has too many entries"
            );
            // The next entry of the innermost directory that has one.
            loop {
                let Some((directory, last)) = open.last_mut() else {
                    let end = self.input.read(&mut [0])?;
                    ensure!(end == 0, "a NAR has more after its end");
                    return Ok(found);
                };
                match &*self.token()? {
                    b"entry" => {
                        self.expect("(")?;
                        self.expect("name")?;
                        let name = self.token()?;
                        ensure!(
                            !name.is_empty()
                                && name != b"."
                                && name != b".."
                                && !name.contains(&b'/')
                                && !name.contains(&0),
                            "bad name in a NAR"
                        );
                        // As Nix writes them, so no two are equal.
                        ensure!(*last < name, "the names in a NAR are not sorted");
                        self.expect("node")?;
                        let text = String::from_utf8_lossy(&name);
                        path = if directory.is_empty() {
                            text.into_owned()
                        } else {
                            format!("{directory}/{text}")
                        };
                        *last = name;
                        break;
                    }
                    b")" => {
                        if last.is_empty() {
                            let mut path = std::mem::take(directory);
                            if path.is_empty() {
                                path.push('.');
                            }
                            path_bytes += path.len();
                            directories -= 1;
                            found.insert(
                                path,
                                NarEntryMeta {
                                    kind: "directory",
                                    executable: false,
                                    size: 0,
                                    digest: [0; 32],
                                },
                            );
                        }
                        open.pop();
                        if !open.is_empty() {
                            self.expect(")")?;
                        }
                    }
                    _ => bail!("expected an entry in a NAR"),
                }
            }
        }
    }
}

/// Every file path that differs between two NARs.
fn diff_nars(original: impl Read, rebuilt: impl Read) -> anyhow::Result<Vec<ReproDiffFile>> {
    let read = |input| NarReader { input }.entries();
    let before = read(Box::new(original) as Box<dyn Read>).context("read the original NAR")?;
    let after = read(Box::new(rebuilt) as Box<dyn Read>).context("read the rebuilt NAR")?;
    let size = |meta: Option<&NarEntryMeta>| {
        let meta = meta.filter(|meta| meta.kind != "directory")?;
        i64::try_from(meta.size).ok()
    };
    let mut paths: Vec<&String> = before.keys().chain(after.keys()).collect();
    paths.sort_unstable();
    paths.dedup();
    let differing = paths.into_iter().filter_map(|path| {
        let (old, new) = (before.get(path), after.get(path));
        let kind = match (old, new) {
            (Some(old), Some(new)) if old == new => return None,
            (Some(_), Some(_)) => "modified",
            (Some(_), None) => "removed",
            (None, _) => "added",
        };
        Some(ReproDiffFile {
            path: path.clone(),
            kind: kind.to_owned(),
            original_size: size(old),
            check_size: size(new),
        })
    });
    Ok(differing.collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::tests::fixture::ProjectFixture;
    use crate::tests::objects::Objects;
    use crate::tests::update;

    fn text(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        out.extend_from_slice(bytes);
        out.resize(out.len().next_multiple_of(8), 0);
    }

    fn texts(items: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        items.iter().for_each(|item| text(&mut out, item));
        out
    }

    /// The tokens of a directory with `files`, whose names are sorted.
    fn directory(files: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut out = texts(&[b"(", b"type", b"directory"]);
        for (name, node) in files {
            out.extend(texts(&[b"entry", b"(", b"name", name.as_bytes(), b"node"]));
            out.extend(node);
            text(&mut out, b")");
        }
        text(&mut out, b")");
        out
    }

    fn file(body: &[u8]) -> Vec<u8> {
        texts(&[b"(", b"type", b"regular", b"contents", body, b")"])
    }

    fn nar(node: Vec<u8>) -> Vec<u8> {
        let mut out = texts(&[b"nix-archive-1"]);
        out.extend(node);
        out
    }

    #[test]
    fn differing_files_are_found_in_nested_directories() {
        let link = |target: &[u8]| texts(&[b"(", b"type", b"symlink", b"target", target, b")"]);
        let script = texts(&[
            b"(",
            b"type",
            b"regular",
            b"executable",
            b"",
            b"contents",
            b"same",
            b")",
        ]);
        let original = nar(directory(&[
            (
                "bin",
                directory(&[("app", file(b"old")), ("tool", file(b"same"))]),
            ),
            ("empty", directory(&[])),
            ("gone", file(b"123")),
            ("link", link(b"bin/app")),
        ]));
        let rebuilt = nar(directory(&[
            (
                "bin",
                directory(&[("app", file(b"newer")), ("tool", script)]),
            ),
            ("empty", directory(&[])),
            ("link", link(b"bin/app")),
            ("new", file(b"4567")),
            ("spare", directory(&[("log", directory(&[]))])),
        ]));
        let diff = diff_nars(&*original, &*rebuilt).unwrap();
        let found: Vec<_> = diff
            .iter()
            .map(|file| {
                (
                    &*file.path,
                    &*file.kind,
                    file.original_size,
                    file.check_size,
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                ("bin/app", "modified", Some(3), Some(5)),
                ("bin/tool", "modified", Some(4), Some(4)),
                ("gone", "removed", Some(3), None),
                ("new", "added", None, Some(4)),
                ("spare/log", "added", None, None),
            ]
        );
        // An empty directory in place of a file, and nothing else.
        let empty = diff_nars(&*nar(directory(&[])), &*nar(file(b""))).unwrap();
        assert_eq!((&*empty[0].path, empty.len()), (".", 1));
        assert_eq!(diff_nars(&*original, &*original).unwrap(), []);
        let single = diff_nars(&*nar(file(b"a")), &*nar(file(b"b"))).unwrap();
        assert_eq!(single[0].path, ".");
    }

    #[test]
    fn a_forged_nar_is_an_error_and_not_a_crash() {
        let good = nar(directory(&[("a", file(b"x"))]));
        let read = |nar: &[u8]| NarReader { input: nar }.entries();
        assert_eq!(read(&good).unwrap().len(), 1);
        for end in 0..good.len() {
            assert!(read(&good[..end]).is_err(), "cut at {end}");
        }
        let huge = {
            let mut nar = nar(texts(&[b"(", b"type", b"regular", b"contents"]));
            nar.extend(u64::MAX.to_le_bytes());
            nar
        };
        let long_token = [texts(&[b"nix-archive-1"]), u64::MAX.to_le_bytes().to_vec()].concat();
        let mut deep = texts(&[b"nix-archive-1"]);
        for _ in 0..100_000 {
            let open: &[&[u8]] = &[
                b"(",
                b"type",
                b"directory",
                b"entry",
                b"(",
                b"name",
                b"d",
                b"node",
            ];
            deep.extend(texts(open));
        }
        let mut padded = good.clone();
        let x = padded.iter().rposition(|byte| *byte == b'x').unwrap();
        padded[x + 1] = 1;
        let named = |name: &str| nar(directory(&[(name, file(b""))]));
        let twice = nar(directory(&[("a", file(b"")), ("a", file(b""))]));
        for (what, bad) in [
            ("huge", huge),
            ("long token", long_token),
            ("deep", deep),
            ("padding", padded),
            ("slash", named("a/b")),
            ("parent", named("..")),
            ("twice", twice),
            ("trailing", [good.clone(), vec![0; 8]].concat()),
        ] {
            assert!(read(&bad).is_err(), "{what}");
        }
    }

    fn output(name: &str, original: &str, rebuilt: &str) -> ReproOutput {
        ReproOutput {
            name: name.into(),
            store_path: format!("/nix/store/{}-app-{name}", "a".repeat(32)),
            original_hash: original.into(),
            rebuilt_hash: rebuilt.into(),
            has_nars: original != rebuilt,
        }
    }

    #[tokio::test]
    async fn a_result_keeps_the_nars_of_differing_outputs_until_they_expire() {
        let f = ProjectFixture::new("alice/repro").await;
        let mut objects = Objects::new();
        let commit = objects.commit_files(1, &[], "1", &[("flake.nix", "{ }")]);
        f.push(objects, vec![update("main", None, Some(&commit))])
            .await;
        let commit = hex::encode(commit);
        let project = rows::project_id(&*f.project().await);
        let alice = &f.alice.user.id;
        let derivation = format!("/nix/store/{}-app.drv", "0".repeat(32));
        let nars = tempfile::tempdir().unwrap();
        for (rebuilt, body) in [(false, b"v1"), (true, b"v2")] {
            let name = ReproOutput::nar_name(&derivation, 1, rebuilt).unwrap();
            let nar = nar(directory(&[("bin", file(body))]));
            std::fs::write(nars.path().join(name), nar).unwrap();
        }
        let outcome = ReproOutcome {
            derivation,
            // What a runner says does not matter: the hashes do.
            status: ReproStatus::Reproducible,
            outputs: vec![output("dev", "same", "same"), output("out", "one", "two")],
            log: "built\n".into(),
        };
        let names = ["app".to_owned(), "default".to_owned()];
        let rebuilt = Rebuilt {
            project: &project,
            commit: &commit,
            system: "x86_64-linux",
            kind: "packages",
            names: &names,
        };
        let recorded = record(&f.state, &rebuilt, &outcome, Some(nars.path())).await;
        assert_eq!(recorded.unwrap(), ReproStatus::Differs);
        assert_eq!(std::fs::read_dir(nars.path()).unwrap().count(), 0);

        let view = async || {
            get_reproducibility_inner(&f.state, alice, &project, f.path)
                .await
                .unwrap()
        };
        let results = view().await.results;
        assert_eq!(results.len(), 2);
        for result in &results {
            assert_eq!(result.status, "differs");
            assert!(result.store_path.as_deref().unwrap().ends_with("-app-out"));
            assert_eq!(result.diff_files.len(), 1);
            assert_eq!(result.diff_files[0].path, "bin");
            assert!(result.outputs[0].reproducible && result.outputs[0].original_nar_url.is_none());
            assert!(!result.outputs[1].reproducible);
            let url = result.outputs[1].rebuilt_nar_url.as_deref().unwrap();
            let rest = url.strip_prefix("/api/v1/projects/alice/repro/").unwrap();
            let reply = f.rest_reply(&f.alice, "GET", rest, &[], None).await;
            assert_eq!(reply.status, 200, "{url}");
            assert_eq!(*reply.body, *nar(directory(&[("bin", file(b"v2"))])));
        }

        purge(&f.state, now_millis()).await.unwrap();
        assert!(
            view().await.results[0].outputs[1]
                .original_nar_url
                .is_some()
        );
        let later = now_millis() + REPRO_NAR_TTL_MS + 1000;
        assert_eq!(purge(&f.state, later).await.unwrap(), 2);
        assert!(
            view().await.results[0].outputs[1]
                .original_nar_url
                .is_none()
        );
        let left = std::fs::read_dir(ProjectFiles::ReproNars.dir(&f.state.data_dir, &project));
        assert_eq!(left.unwrap().count(), 0);

        // Only the newest result of each output stays, and the page has those that trunk still has.
        let outcome = ReproOutcome {
            outputs: vec![output("out", "same", "same")],
            ..outcome
        };
        for expected in [2, 2] {
            record(&f.state, &rebuilt, &outcome, None).await.unwrap();
            let count = "SELECT count(*) FROM shelter_reproducibility_results";
            let count = f.state.db.query_one_raw(statement(count, [])).await;
            let count: i64 = count.unwrap().unwrap().try_get_by_index(0).unwrap();
            assert_eq!(count, expected);
        }
        let trunk =
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status, manifest)
             VALUES (?, 'trunk', 'now', ?, 'passed', ?)";
        let manifest = r#"{"outputs":[{"kind":"packages","system":"x86_64-linux","name":"app"}]}"#;
        let values = [
            project.as_str().into(),
            commit.as_str().into(),
            manifest.into(),
        ];
        f.state
            .db
            .execute_raw(statement(trunk, values))
            .await
            .unwrap();
        let shown = view().await.results;
        assert_eq!((shown.len(), &*shown[0].output_name), (1, "app"));
    }
}
