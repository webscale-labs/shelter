//! What CI adds to the binary cache of a project, and what is cleaned from it.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbErr, FromQueryResult};
use shelter_proto::runner::{BuildPlan, CacheAttempt, JobLimits};
use treat::assets::sqlx::{self, SqliteConnection};
use treat::extract::Extract;

use super::ci::guest::{self, PreparedGuest};
use super::ci::{CheckStatus, Runner};
use crate::AppState;
use crate::server::access;
use crate::server::auth::SignedIn;
use crate::server::cache_storage::{BuildArtifact, CacheCleanup, CacheRoots};
use crate::server::ci_automation::{DEV_SHELLS, Job, Outcome, PACKAGES, ends_before, persist};
use crate::server::ci_manifest::{Manifest, decode_stored_manifest, packages_to_build};
use crate::server::db::write_txn;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_cache::{self, Bundle};
use crate::server::nix_diff::ClosureSnapshot;
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::project::Project;
use crate::server::proposals::rows::project_id;
use crate::server::query::{exists, scalar, statement};
use crate::server::storage::{ProjectId as StorageProjectId, Storage, now_millis};
use crate::server::text::tail;
use crate::server::typeid::ProjectId;

/// The end of the reason why a package is not in the binary cache.
pub(super) const MAX_EXPORT_ERROR_BYTES: usize = 2048;
/// The derivations that one cache job adds. Another job takes the rest.
pub(super) const MAX_CACHE_JOB: usize = 64;
/// How many cache jobs in a row may come to nothing before no other follows them.
const MAX_CACHE_FAILURES: i64 = 3;
/// How often the server looks for packages of trunk that no job is about to add to the binary cache.
pub(super) const CACHE_SCAN_INTERVAL: Duration = Duration::from_secs(60 * 60);

#[treat::schema]
pub struct BinaryCacheGcStatus {
    pub reclaimable_nars: i64,
    pub protected_nars: i64,
    pub protected_commits: i64,
    /// The builds that these numbers keep. A cleanup takes this and `reclaimable_nars`.
    pub keep_trunk_builds: i64,
    pub can_maintain: bool,
}

#[treat::schema]
pub struct BinaryCacheGcResult {
    pub removed_nars: i64,
    pub kept_nars: i64,
}

/// Plans a cleanup of the project's binary cache, and gives how many commits it keeps the builds of.
///
/// It keeps, with all outputs and the runtime closure of each, the packages of published releases,
/// those of the latest `keep` commits that trunk jobs built something of, and those that trunk has
/// now. CI builds only what a push changed, so the last ones can be older than any `keep`.
///
/// It fails while a job of trunk runs: that job publishes its NARs one by one, and names what they are
/// only once all are there.
async fn plan_cleanup(
    tx: &mut SqliteConnection,
    project: &Project,
    keep: i64,
) -> ApiResult<(CacheCleanup, usize)> {
    let id = project_id(project);
    let id = id.as_str();
    let publishing: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sandbox_jobs
                        WHERE project_id = ? AND kind IN ('trunk', 'cache') AND status = 'running')",
    )
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if publishing {
        return Err(ApiError::conflict(
            "cache_busy",
            "A job of trunk is running and may be publishing packages. Try again once it has ended.",
        ));
    }
    let mut commits: HashSet<String> = sqlx::query_scalar(
        "SELECT commit_id FROM releases WHERE project_id = ? AND commit_id IS NOT NULL",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    commits.extend(Storage::recent_build_commits(tx, project.id, keep).await?);
    let paths: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(artifact.value, '$.store_path')
         FROM releases, json_each(releases.artifacts) artifact WHERE project_id = ?",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;

    // What trunk has now is what its newest evaluation for each system says. If that failed, the
    // one before still protects the packages it found.
    const NEWEST: &str = "SELECT MAX(id) FROM sandbox_jobs
        WHERE project_id = ?1 AND kind = 'trunk' AND manifest IS NOT NULL GROUP BY target_system";
    let outputs: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT output.value ->> '$.kind', job.target_system, output.value ->> '$.name'
         FROM sandbox_jobs job, json_each(job.manifest, '$.outputs') output
         WHERE job.id IN ({NEWEST}) AND output.value ->> '$.system' = job.target_system"
    )))
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    let kept_commits = serde_json::to_string(&commits).map_err(ApiError::internal)?;
    // The jobs first: a project keeps the manifest of every commit, and reading one takes a while.
    let derivations: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "WITH newest (id) AS MATERIALIZED ({NEWEST}),
              kept (id, whole) AS MATERIALIZED (
                  SELECT id, 0 FROM newest
                  UNION ALL
                  SELECT job.id, 1 FROM json_each(?2) wanted CROSS JOIN sandbox_jobs job
                  WHERE job.project_id = ?1 AND job.commit_id = wanted.value
                      AND job.kind IN ('trunk', 'eval') AND job.manifest IS NOT NULL)
         SELECT DISTINCT output.value ->> '$.derivation'
         FROM kept CROSS JOIN sandbox_jobs job ON job.id = kept.id
             CROSS JOIN json_each(job.manifest, '$.outputs') output
         WHERE (kept.whole OR output.value ->> '$.system' = job.target_system)
             AND output.value ->> '$.derivation' IS NOT NULL"
    )))
    .bind(id)
    .bind(kept_commits)
    .fetch_all(&mut *tx)
    .await?;

    let kept = commits.len();
    let roots = CacheRoots {
        commits,
        derivations: derivations.into_iter().collect(),
        outputs: outputs.into_iter().collect(),
        paths: paths.into_iter().flatten().collect(),
    };
    let cleanup = Storage::plan_cache_cleanup(tx, project.id, &roots).await?;
    if !cleanup.remove.is_empty() {
        let evaluated: bool =
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT EXISTS ({NEWEST})")))
                .bind(id)
                .fetch_one(&mut *tx)
                .await?;
        if !evaluated {
            return Err(ApiError::conflict(
                "trunk_not_evaluated",
                "CI has not evaluated trunk yet, so it is unknown which packages trunk still has.",
            ));
        }
    }
    Ok((cleanup, kept))
}

/// The builds that a cleanup keeps for the number that someone asked for.
fn kept_builds(asked: i64) -> i64 {
    asked.clamp(1, 100)
}

/// What a cleanup of the project's binary cache that keeps the latest `keep_trunk_builds` trunk
/// builds would remove ([`plan_cleanup`]).
#[treat::rpc(browser)]
pub async fn binary_cache_gc_preview(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: i64,
) -> ApiResult<BinaryCacheGcStatus> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = project_id(&project);
    let can_maintain =
        crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await?;
    let keep = kept_builds(keep_trunk_builds);
    let mut tx = project.storage.read_tx().await?;
    let (cleanup, commits) = plan_cleanup(&mut tx, &project, keep).await?;
    Ok(BinaryCacheGcStatus {
        reclaimable_nars: saturating_i64(cleanup.remove.len()),
        protected_nars: saturating_i64(cleanup.kept),
        protected_commits: saturating_i64(commits),
        keep_trunk_builds: keep,
        can_maintain,
    })
}

/// Cleans the project's binary cache, for its maintainers. It removes at most the
/// `reclaimable_nars` that the preview for the same `keep_trunk_builds` told them, and fails if
/// there is more to remove by now.
#[treat::rpc(browser)]
pub async fn run_binary_cache_gc(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    keep_trunk_builds: i64,
    reclaimable_nars: i64,
) -> ApiResult<BinaryCacheGcResult> {
    let project_path = access::project_path(state, &viewer.user().id, &path).await?;
    let project = state.registry.get(&project_path).await?;
    let project_type_id = project_id(&project);
    if !crate::server::projects::can_maintain(&state.db, &project_type_id, viewer.user()).await? {
        return Err(ApiError::forbidden(
            "Only project maintainers can run binary cache garbage collection.",
        ));
    }
    clean_binary_cache(&project, keep_trunk_builds, reclaimable_nars).await
}

pub(crate) async fn clean_binary_cache(
    project: &Project,
    keep_trunk_builds: i64,
    reclaimable_nars: i64,
) -> ApiResult<BinaryCacheGcResult> {
    let storage = &project.storage;
    // Planned and done in one write transaction: no job starts to publish, and no release pins a
    // package, in between.
    let mut tx = storage.write_tx().await?;
    let (cleanup, _) = plan_cleanup(&mut tx, project, kept_builds(keep_trunk_builds)).await?;
    let removed_nars = saturating_i64(cleanup.remove.len());
    if removed_nars > reclaimable_nars {
        return Err(ApiError::conflict(
            "cache_changed",
            format!(
                "The cache changed: this would remove {removed_nars} NARs now, not \
                 {reclaimable_nars}. Look at the new number and try again."
            ),
        ));
    }
    storage.clean_cache(&mut tx, project.id, &cleanup).await?;
    tx.commit().await?;
    Ok(BinaryCacheGcResult {
        removed_nars,
        kept_nars: saturating_i64(cleanup.kept),
    })
}

/// A store path a trunk build published: enough to pin it as a release download and construct its
/// runtime closure snapshot.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct Published {
    pub(super) store_path: String,
    pub(super) nar_hash: String,
    pub(super) nar_sha256: String,
    pub(super) nar_size: i64,
    pub(super) deriver: Option<String>,
    pub(super) references: Vec<String>,
}

impl Published {
    /// What the binary cache has as `export`.
    fn held(export: nix_cache::Export, nar_sha256: String) -> Self {
        Self {
            store_path: export.store_path,
            nar_hash: export.nar_hash,
            nar_sha256,
            nar_size: saturating_i64(export.nar_size),
            deriver: export.deriver,
            references: export.references,
        }
    }
}

/// Exports the built packages and their runtime closures from the guest and publishes them to
/// the project's Nix binary cache. The host validates the whole export (hashes, sizes,
/// references) before it stores any of it, then publishes one NAR at a time; a failure is reported
/// in the build log, never silently. Returns the log and the entries that were published.
pub(super) async fn publish_cache(
    runner: &Runner,
    guest: &PreparedGuest,
    project: &Project,
    packages: &[&str],
) -> (String, Vec<Published>) {
    let mut log = String::new();
    let file = match guest::export_cache(runner, guest, packages).await {
        Ok(file) => file,
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export failed: {error:#}");
            return (log, Vec::new());
        }
    };
    let bundle = match blocking(move || Bundle::open(file)).await {
        Ok(bundle) => Arc::new(bundle),
        Err(error) => {
            let _ = writeln!(log, "\nNix binary cache: export rejected: {error:#}");
            return (log, Vec::new());
        }
    };
    publish_bundle(project, bundle).await
}

/// Publishes the entries of a validated export, as [`publish_cache`] says. Gives none if one could not
/// be stored, as a package without all of its closure is of no use. A later job tries it again.
pub(super) async fn publish_bundle(
    project: &Project,
    bundle: Arc<Bundle>,
) -> (String, Vec<Published>) {
    let mut log = String::new();
    let mut published = Vec::with_capacity(bundle.count());
    for index in 0..bundle.count() {
        let source = bundle.clone();
        let entry = match blocking(move || source.entry(index)).await {
            Ok(entry) => entry,
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not read the export: {error:#}"
                );
                return (log, Vec::new());
            }
        };
        let export = entry.export();
        match nix_cache::publish(&project.storage, project.id, &entry).await {
            // What the cache holds, which may be an earlier build of the same path.
            Ok(stored) => published.push(Published {
                deriver: export.deriver.clone(),
                ..Published::held(stored.export, stored.nar_sha256)
            }),
            Err(error) => {
                let _ = writeln!(
                    log,
                    "\nNix binary cache: could not publish {}: {error}",
                    export.store_path
                );
                return (log, Vec::new());
            }
        }
    }
    let _ = writeln!(
        log,
        "\nNix binary cache: published {} store path(s).",
        published.len()
    );
    (log, published)
}

/// Runs `work`, which hashes or reads files, on a blocking thread.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

/// Whether `path` is the output `out` of the derivation `drv`, whose name has no suffix, unlike
/// that of `dev` or `man`. Every closure of a package is of the same output, so that closures of
/// different commits compare.
pub(super) fn is_main_output(drv: &str, path: &str) -> bool {
    let name = nix_store::parse(path).map(|(_, name)| name);
    let built = nix_store::parse(drv).and_then(|(_, name)| name.strip_suffix(".drv"));
    name.is_some() && name == built
}

/// Records the outputs of `manifest`'s packages in `published` as this commit's builds, keyed by
/// attribute and system. Only a top-level package output is recorded: its deriver is the
/// manifest output's derivation, so runtime-closure entries (which share no such deriver) are
/// skipped. Without `passed`, the checks of the commit did not pass: that records only the closures,
/// as a release takes what is recorded as a build.
pub(super) async fn record_published(
    (storage, project): (&Storage, StorageProjectId),
    (commit, passed): (&str, bool),
    manifest: &Manifest,
    published: &[Published],
) -> anyhow::Result<()> {
    let builds: Vec<BuildArtifact> = manifest
        .outputs
        .iter()
        .filter(|output| {
            output.kind == PACKAGES || (output.kind == DEV_SHELLS && output.name == "default")
        })
        .filter_map(|output| {
            let system = output.system.as_deref()?;
            let derivation = output.derivation.as_deref()?;
            // Another one of its outputs, such as `dev`, never stands for the package.
            let main = manifest.main_output(derivation);
            let entry = published.iter().find(|entry| match main {
                Some(main) => entry.store_path == main,
                None => {
                    entry.deriver.as_deref() == Some(derivation)
                        && is_main_output(derivation, &entry.store_path)
                }
            })?;
            Some(BuildArtifact {
                kind: output.kind.clone(),
                attr: output.name.clone(),
                system: system.to_owned(),
                store_path: entry.store_path.clone(),
                nar_hash: entry.nar_hash.clone(),
                nar_sha256: entry.nar_sha256.clone(),
                nar_size: entry.nar_size,
            })
        })
        .collect();
    if builds.is_empty() {
        return Ok(());
    }
    let now = now_millis();
    if passed {
        storage
            .record_builds(project, commit, &builds, now)
            .await
            .context("record the build's outputs")?;
    }
    let graph: std::collections::HashMap<&str, (u64, &[String])> = published
        .iter()
        .filter_map(|entry| {
            let size = u64::try_from(entry.nar_size).ok()?;
            Some((
                entry.store_path.as_str(),
                (size, entry.references.as_slice()),
            ))
        })
        .collect();
    let snapshots: Vec<(String, String, String)> = builds
        .iter()
        .filter_map(|build| {
            let snap = ClosureSnapshot::from_closure_graph(&build.store_path, &graph)?;
            let json = snap.to_json()?;
            let key_attr = if build.kind == DEV_SHELLS {
                format!("devShells.{}", build.attr)
            } else {
                build.attr.clone()
            };
            Some((key_attr, build.system.clone(), json))
        })
        .collect();
    if !snapshots.is_empty() {
        storage
            .record_closure_snapshots(project, commit, &snapshots, now)
            .await
            .context("record the build's closure snapshots")?;
    }
    Ok(())
}

/// Records what a job of `commit` published, and which derivations are in the binary cache with all their
/// outputs now. Those of `attempted` that are not have failed once more. Gives whether there was any.
/// `passed` is as in [`record_published`].
pub(super) async fn record_exports(
    (storage, project): (&Storage, StorageProjectId),
    (commit, passed): (&str, bool),
    manifest: &Manifest,
    attempted: &[CacheAttempt],
    published: &[Published],
) -> anyhow::Result<bool> {
    record_published((storage, project), (commit, passed), manifest, published).await?;
    let held: HashSet<&str> = published
        .iter()
        .map(|entry| entry.store_path.as_str())
        .collect();
    // The closure of another package can bring some of its outputs, but not all.
    let complete: BTreeSet<&str> = manifest
        .drv_outputs
        .keys()
        .filter(|derivation| {
            manifest
                .outputs_of(derivation)
                .is_some_and(|outputs| outputs.iter().all(|path| held.contains(path.as_str())))
        })
        .map(String::as_str)
        .collect();
    // A remote runner says what it attempted.
    let failed: BTreeMap<&str, &str> = attempted
        .iter()
        .filter(|attempt| {
            !complete.contains(attempt.derivation.as_str())
                && manifest
                    .outputs
                    .iter()
                    .any(|output| output.derivation.as_ref() == Some(&attempt.derivation))
        })
        .map(|attempt| {
            let error = attempt.error.as_deref();
            let error = error.unwrap_or("It was added, but maybe not with all of its outputs.");
            (
                attempt.derivation.as_str(),
                tail(error, MAX_EXPORT_ERROR_BYTES),
            )
        })
        .collect();
    storage
        .record_exports(project, &complete, &failed, now_millis())
        .await?;
    Ok(!complete.is_empty() || !failed.is_empty())
}

/// The packages for the system of `of`, and the dev shell if the project caches it, that the binary cache
/// lacks, in the order to add them. Records those of the commit that it has and no job recorded.
pub(super) async fn missing_from_cache(
    state: &AppState,
    (storage, project): (&Storage, StorageProjectId),
    of: CacheTarget<'_>,
    manifest: &Manifest,
) -> anyhow::Result<Vec<String>> {
    let shells = project_caches_dev_shells(&state.db, of.project_id).await?;
    let wanted = packages_to_build(manifest, None, of.system, shells)
        .into_iter()
        .map(|drv| (drv.to_owned(), manifest.outputs_of(drv)))
        .collect();
    let (missing, unrecorded) = storage.missing_exports(project, &wanted).await?;
    if !unrecorded.is_empty() {
        let mut held = Vec::new();
        for (narinfo, nar) in unrecorded.into_iter().flat_map(|(_, paths)| paths) {
            // An asset is named by the SHA-256 of its bytes.
            let export = nix_cache::Export::from_narinfo(&narinfo)?;
            held.push(Published::held(export, nar));
        }
        let commit = (of.commit, of.has_passed(&state.db).await?);
        record_exports((storage, project), commit, manifest, &[], &held).await?;
    }
    Ok(missing)
}

/// Queues what [`queue_cache_jobs`] does for trunk's newest push of every project, for what no job is about to
/// add: a server that stopped between two jobs left that.
pub(crate) async fn queue_missing_cache_jobs(state: &AppState) -> Result<(), DbErr> {
    let pushes = state
        .db
        .query_all_raw(statement(
            "SELECT project_id, max(id) FROM sandbox_jobs WHERE kind = 'trunk' GROUP BY project_id",
            [],
        ))
        .await?;
    for push in pushes {
        let (project, id): (ProjectId, i64) =
            (push.try_get_by_index(0)?, push.try_get_by_index(1)?);
        if let Err(error) = queue_cache_jobs(state, &project, id, false).await {
            tracing::warn!(
                project = project.as_str(),
                "could not look for packages that the binary cache lacks: {error:#}"
            );
        }
    }
    Ok(())
}

/// Queues the job after a cache job of `project` that is over, if trunk's newest push still lacks something.
pub(super) async fn queue_next_cache_job(
    state: &AppState,
    project: &ProjectId,
) -> anyhow::Result<()> {
    let newest = "SELECT max(id) FROM sandbox_jobs WHERE project_id = ? AND kind = 'trunk'";
    let newest: Option<Option<i64>> = scalar(&state.db, newest, [project.as_str().into()]).await?;
    match newest.flatten() {
        Some(id) => queue_cache_jobs(state, project, id, false).await,
        None => Ok(()),
    }
}

/// Queues jobs that add what the binary cache lacks of trunk, once the push that the trunk job `id` is of has
/// no job left that waits or runs. Its effects are queued then, so they come first. `built` says that it was
/// just built: then those that came to nothing before don't count.
pub(super) async fn queue_cache_jobs(
    state: &AppState,
    project: &ProjectId,
    id: i64,
    built: bool,
) -> anyhow::Result<()> {
    #[derive(FromQueryResult)]
    struct Build {
        commit_id: String,
        target_system: String,
        status: CheckStatus,
        pending: bool,
        manifest: Option<String>,
    }
    let builds = Build::find_by_statement(statement(
        format!(
            "SELECT j.commit_id, j.target_system, j.status, j.manifest,
                    j.status = 'running' OR (j.status = 'queued' AND NOT {}) AS pending
             FROM sandbox_jobs own JOIN sandbox_jobs j
                 ON j.project_id = own.project_id AND j.kind = own.kind
                 AND CAST(j.job_key AS INTEGER) = CAST(own.job_key AS INTEGER)
             WHERE own.id = ? AND own.kind = 'trunk'",
            super::ci_runners::abandoned(state.ci.is_some())
        ),
        [id.into()],
    ))
    .all(&state.db)
    .await?;
    if builds.iter().any(|build| build.pending) {
        return Ok(());
    }
    for build in builds {
        let of = CacheTarget {
            project_id: project,
            commit: &build.commit_id,
            system: &build.target_system,
        };
        let Some(manifest) = build
            .manifest
            // One package that is broken or slow keeps no other out, and a slow one gets more time.
            .filter(|_| {
                matches!(
                    build.status,
                    CheckStatus::Passed | CheckStatus::Failed | CheckStatus::TimedOut
                )
            })
        else {
            continue;
        };
        // Without opening the project: this looks at those that nobody uses too.
        if !wants_cache_job(&state.db, of, built).await? {
            continue;
        }
        let held = (state.registry.storage(), project.storage_id());
        let manifest = decode_stored_manifest(&manifest)?;
        queue_cache_job(state, held, of, built, &manifest).await?;
    }
    Ok(())
}

/// The flake whose packages belong in the binary cache.
#[derive(Clone, Copy)]
pub(super) struct CacheTarget<'a> {
    project_id: &'a ProjectId,
    commit: &'a str,
    system: &'a str,
}

impl CacheTarget<'_> {
    /// Whether a build of trunk passed for this commit and system.
    async fn has_passed(self, db: &DatabaseConnection) -> Result<bool, DbErr> {
        let sql = "SELECT 1 FROM sandbox_jobs
             WHERE project_id = ? AND commit_id = ? AND target_system = ? AND kind = 'trunk'
               AND (status = 'passed' OR effects_ready = 1) LIMIT 1";
        let of = [
            self.project_id.as_str().into(),
            self.commit.into(),
            self.system.into(),
        ];
        exists(db, sql, of).await
    }
}

impl<'a> From<&'a Job> for CacheTarget<'a> {
    fn from(job: &'a Job) -> Self {
        Self {
            project_id: &job.project_id,
            commit: &job.commit_id,
            system: &job.target_system,
        }
    }
}

/// Whether a job may add to the binary cache what it lacks of the flake `of`: it is still trunk's, no other
/// job does so now, and nobody clears the build cache
/// ([`hold_cache_jobs`](super::ci_runners::hold_cache_jobs)). Unless trunk was just `built`, none may wait
/// either, and the last [`MAX_CACHE_FAILURES`] must not all have come to nothing.
async fn wants_cache_job(
    db: &impl ConnectionTrait,
    of: CacheTarget<'_>,
    built: bool,
) -> Result<bool, DbErr> {
    exists(
        db,
        "SELECT 1 WHERE ?3 = (SELECT commit_id FROM sandbox_jobs
                              WHERE project_id = ?1 AND kind = 'trunk' AND target_system = ?2
                              ORDER BY id DESC LIMIT 1)
             AND NOT EXISTS (SELECT 1 FROM sandbox_jobs
                             WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2
                                 AND commit_id = ?3 AND (status = 'running'
                                     OR (NOT ?4 AND (status = 'queued' OR cache_failures >= ?5))))
             AND NOT EXISTS (SELECT 1 FROM ci_projects WHERE project_id = ?1 AND cache_held = 1)",
        [
            of.project_id.as_str().into(),
            of.system.into(),
            of.commit.into(),
            built.into(),
            MAX_CACHE_FAILURES.into(),
        ],
    )
    .await
}

/// Queues a job that adds what the binary cache lacks of the flake `manifest`, if it [may](wants_cache_job).
/// It takes the place of those before it.
async fn queue_cache_job(
    state: &AppState,
    (storage, project): (&Storage, StorageProjectId),
    of: CacheTarget<'_>,
    built: bool,
    manifest: &Manifest,
) -> anyhow::Result<()> {
    if missing_from_cache(state, (storage, project), of, manifest)
        .await?
        .is_empty()
    {
        return Ok(());
    }
    let txn = write_txn(&state.db).await?;
    if !wants_cache_job(&txn, of, built).await? {
        return Ok(());
    }
    let values = [
        of.project_id.as_str().into(),
        of.system.into(),
        of.commit.into(),
        built.into(),
    ];
    // The number after the last job makes the key unique.
    txn.execute_raw(statement(
        "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, cache_failures)
         SELECT ?1, 'cache', (SELECT max(id) + 1 FROM sandbox_jobs) || ':' || ?2, ?3, ?2,
                CASE WHEN ?4 THEN 0 ELSE coalesce((
                    SELECT max(cache_failures) FROM sandbox_jobs
                    WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2
                        AND commit_id = ?3), 0) END",
        values.clone(),
    ))
    .await?;
    let [project_id, system, ..] = values;
    txn.execute_raw(statement(
        "DELETE FROM sandbox_jobs
         WHERE project_id = ?1 AND kind = 'cache' AND target_system = ?2 AND status <> 'running'
             AND id < (SELECT max(id) FROM sandbox_jobs WHERE project_id = ?1 AND kind = 'cache'
                       AND target_system = ?2)",
        [project_id, system],
    ))
    .await?;
    txn.commit().await?;
    state.runner_hub.notify_jobs();
    Ok(())
}

/// Records what a cache job that `attempted` some derivations left in the binary cache. Gives whether any of
/// them counts. Another job follows for the rest once this one is over. That ends, as a derivation counts only
/// a few times, and so do jobs in which none does.
pub(super) async fn finish_cache_job(
    db: &DatabaseConnection,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    attempted: &[CacheAttempt],
    published: &[Published],
    log: &mut String,
) -> anyhow::Result<bool> {
    let progress = persist(async || {
        let held = (&*project.storage, project.id);
        let passed = CacheTarget::from(job).has_passed(db).await?;
        let commit = (&*job.commit_id, passed);
        record_exports(held, commit, manifest, attempted, published).await
    })
    .await?;
    let _ = writeln!(log, "Tried {} derivation(s).", attempted.len());
    Ok(progress)
}

/// Adds to the binary cache what it lacks of the flake in `vm`, one derivation at a time.
pub(super) async fn fill_cache(
    state: &AppState,
    runner: &Runner,
    vm: &PreparedGuest,
    project: &Project,
    job: &Job,
    manifest: &Manifest,
    plan: &BuildPlan,
    mut log: String,
) -> anyhow::Result<Outcome> {
    let limits = JobLimits::default();
    let time = (Instant::now(), limits.cache_total_secs);
    let mut attempted = Vec::new();
    let mut published = Vec::new();
    for (index, derivation) in plan.packages.iter().enumerate() {
        let others = "Other work goes first";
        if ends_before(state, runner, job, plan, index, time, others, &mut log).await {
            break;
        }
        let limit = Duration::from_secs(limits.optional_build_secs);
        let error = match guest::build(vm, derivation, limit).await {
            Ok(()) => {
                let (lines, added) = publish_cache(runner, vm, project, &[derivation]).await;
                log.push_str(&lines);
                let failed = added.is_empty().then(|| lines.trim().to_owned());
                published.extend(added);
                failed
            }
            Err(error) => {
                let _ = writeln!(log, "{derivation}: {error:#}");
                Some(format!("It does not build: {error:#}"))
            }
        };
        if error.is_some() && index > 0 {
            // Perhaps the VM is at fault.
            log.push_str("The next run tries it in a new VM.\n");
            break;
        }
        attempted.push(CacheAttempt {
            derivation: derivation.clone(),
            error,
        });
    }
    let progress = finish_cache_job(
        &state.db, project, job, manifest, &attempted, &published, &mut log,
    )
    .await?;
    Ok(Outcome {
        progress,
        ..Outcome::without_manifest(CheckStatus::Passed, log)
    })
}

pub(super) async fn project_caches_dev_shells(
    db: &DatabaseConnection,
    project_id: &ProjectId,
) -> Result<bool, DbErr> {
    let sql = "SELECT cache_dev_shells FROM projects WHERE id = ?";
    let cached = scalar(db, sql, [project_id.as_str().into()]).await?;
    Ok(cached.unwrap_or(false))
}

#[treat::schema]
pub struct DevShellCacheSetting {
    pub cache_dev_shells: bool,
    pub can_maintain: bool,
}

/// Returns whether a project automatically caches `devShells.<system>.default` on trunk builds.
#[treat::rpc(browser)]
pub async fn project_dev_shell_cache_setting(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
) -> ApiResult<DevShellCacheSetting> {
    let project = access::readable_path(state, &viewer.user().id, &path).await?;
    let cache_dev_shells = project_caches_dev_shells(&state.db, &project.id).await?;
    let can_maintain =
        crate::server::projects::can_maintain(&state.db, &project.id, viewer.user()).await?;
    Ok(DevShellCacheSetting {
        cache_dev_shells,
        can_maintain,
    })
}

/// Toggles automatic `devShells.<system>.default` binary caching on trunk builds (maintainers).
#[treat::rpc(browser)]
pub async fn set_project_dev_shell_cache(
    state: &AppState,
    viewer: Extract<SignedIn>,
    path: String,
    enabled: bool,
) -> ApiResult<DevShellCacheSetting> {
    let refusal = "Only project maintainers can update binary cache settings";
    let project = access::maintained(state, viewer.user(), &path, refusal).await?;
    state
        .db
        .execute_raw(statement(
            "UPDATE projects SET cache_dev_shells = ? WHERE id = ?",
            [enabled.into(), project.id.as_str().into()],
        ))
        .await?;
    Ok(DevShellCacheSetting {
        cache_dev_shells: enabled,
        can_maintain: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::ci;
    use crate::server::ci_automation::BUILD_SYSTEM;
    use crate::server::ci_automation::JobKind;
    use crate::server::ci_evaluations::closure_view;
    use crate::server::ci_manifest::parse_manifest;
    use crate::server::ci_manifest::tests::{hash_of, manifest, path_of};
    use crate::tests::create_project;
    use crate::tests::execute;
    use crate::tests::fixture::ProjectFixture;

    /// An export of one NAR, built by `deriver`.
    fn bundle(store_path: &str, deriver: &str) -> Arc<Bundle> {
        use std::io::Write as _;
        let nar = b"nar";
        let hash = nix_cache::nar_hash(nar);
        let manifest = serde_json::json!({ "entries": [{ "nar_hash": hash, "nar_size": nar.len(),
            "store_path": store_path, "references": [], "deriver": deriver }] })
        .to_string();
        let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
        for (name, body) in [
            ("manifest.json".to_owned(), manifest.as_bytes()),
            (format!("nar/{hash}.nar"), nar),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, body).unwrap();
        }
        let mut file = tar.into_inner().unwrap();
        file.flush().unwrap();
        Arc::new(Bundle::open(file).unwrap())
    }

    #[tokio::test]
    async fn builds_are_published_to_the_project_they_were_made_from() {
        const HASH: &str = "00000000000000000000000000000000";
        let store_path = format!("/nix/store/{HASH}-tool");
        let derivation = format!("/nix/store/{HASH}-tool.drv");
        let manifest = manifest(&[(BUILD_SYSTEM, "tool", &derivation)]);
        for deleted in [false, true] {
            let f = ProjectFixture::new("alice/props").await;
            let commit = f.push_files(&[("flake.nix", "{ }")]).await;
            let commit = hex::encode(commit);
            let id = project_id(&*f.project().await);
            let checkout = ci::export_source(&f.state, &id, &commit).await.unwrap();

            // While the job runs, its project leaves the path and another one takes it.
            if deleted {
                f.delete().await;
            } else {
                f.relocate("alice/old").await;
            }
            create_project(&f.app, f.path).await;
            let other = f.project().await;
            assert_ne!(checkout.project.id, other.id);

            let (log, published) =
                publish_bundle(&checkout.project, bundle(&store_path, &derivation)).await;
            record_published(
                (&checkout.project.storage, checkout.project.id),
                (&commit, true),
                &manifest,
                &published,
            )
            .await
            .unwrap();
            let held = async |project: &Project| {
                let narinfo = project.storage.read_narinfo(project.id, HASH).await;
                let builds = project.storage.read_builds(project.id, &commit).await;
                (narinfo.unwrap().is_some(), builds.unwrap().len())
            };
            assert_eq!(held(&other).await, (false, 0), "{log}");
            let expected = if deleted { (false, 0) } else { (true, 1) };
            assert_eq!(held(&checkout.project).await, expected, "{log}");
            assert_eq!(log.contains("could not publish"), deleted, "{log}");

            // A later export of the same job still finds the project, unless it is gone.
            let again = ci::export_source(&f.state, &id, &commit).await;
            let found = again.ok().map(|checkout| checkout.project.id);
            assert_eq!(found, (!deleted).then_some(checkout.project.id));
        }
    }

    /// An export of store paths: the name, content, references and deriver of each.
    fn export(paths: &[(&str, &str, &[&str], &str)]) -> Arc<Bundle> {
        let mut nars = Vec::new();
        let mut entries = Vec::new();
        for (name, content, references, deriver) in paths {
            let nar = content.as_bytes().to_vec();
            let hash = nix_cache::nar_hash(&nar);
            entries.push(serde_json::json!({
                "nar_hash": hash, "nar_size": nar.len(), "store_path": path_of(name),
                "references": references.iter().map(|name| path_of(name)).collect::<Vec<_>>(),
                "deriver": path_of(deriver),
            }));
            nars.push((format!("nar/{hash}.nar"), nar));
        }
        let manifest = serde_json::json!({ "entries": entries }).to_string();
        nars.insert(0, ("manifest.json".to_owned(), manifest.into_bytes()));
        let mut tar = tar::Builder::new(tempfile::tempfile().unwrap());
        for (name, body) in nars {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            tar.append_data(&mut header, name, &body[..]).unwrap();
        }
        Arc::new(Bundle::open(tar.into_inner().unwrap()).unwrap())
    }

    /// Starts a trunk job of the commit `n`.
    async fn start_trunk(db: &DatabaseConnection, project: &Project, n: usize) -> i64 {
        let id = project_id(project);
        let row = db.query_one_raw(statement(
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, status)
             VALUES (?, 'trunk', ?, ?, 'running') RETURNING id",
            [
                id.as_str().into(),
                n.to_string().into(),
                format!("{n:040x}").into(),
            ],
        ));
        let row = row.await.unwrap().unwrap();
        row.try_get_by_index(0).unwrap()
    }

    /// Runs a trunk job of the commit `n`, whose flake has `packages` (name and derivation) and
    /// which built `paths`.
    async fn trunk(
        db: &DatabaseConnection,
        project: &Project,
        n: usize,
        packages: &[(&str, &str)],
        paths: &[(&str, &str, &[&str], &str)],
    ) {
        let job = start_trunk(db, project, n).await;
        let packages: Vec<(&str, String)> = packages
            .iter()
            .map(|(name, drv)| (*name, path_of(drv)))
            .collect();
        let packages: Vec<(&str, &str, &str)> = packages
            .iter()
            .map(|(name, drv)| (BUILD_SYSTEM, *name, drv.as_str()))
            .collect();
        let manifest = manifest(&packages);
        let (log, published) = publish_bundle(project, export(paths)).await;
        assert_eq!(published.len(), paths.len(), "{log}");
        record_published(
            (&project.storage, project.id),
            (&format!("{n:040x}"), true),
            &manifest,
            &published,
        )
        .await
        .unwrap();
        execute(
            db,
            "UPDATE sandbox_jobs SET status = 'passed', manifest = ? WHERE id = ?",
            [serde_json::to_string(&manifest).unwrap().into(), job.into()],
        )
        .await;
        // Builds are ordered by milliseconds.
        tokio::time::sleep(Duration::from_millis(2)).await;
    }

    async fn is_cached(project: &Project, name: &str) -> bool {
        let hash = hash_of(name);
        let read = project.storage.read_narinfo(project.id, &hash).await;
        read.unwrap().is_some()
    }

    #[tokio::test]
    async fn cleaning_the_cache_keeps_what_trunk_still_has_however_old() {
        let f = ProjectFixture::new("alice/cache-gc").await;
        let project = f.project().await;
        let db = &f.state.db;
        let lib: &[(&str, &str, &[&str], &str)] = &[
            ("lib", "lib", &["libc"], "lib.drv"),
            ("lib-dev", "lib-dev", &["lib"], "lib.drv"),
            ("libc", "libc", &[], "libc.drv"),
        ];
        let gone: (&str, &str, &[&str], &str) = ("gone", "gone", &[], "gone.drv");
        let paths = [lib, &[gone]].concat();
        let packages = [("lib", "lib.drv"), ("gone", "gone.drv")];
        trunk(db, &project, 0, &packages, &paths).await;
        // How a source is fetched changed, which gives the same outputs from another derivation.
        let refetched = lib
            .iter()
            .map(|&(name, nar, refs, _)| (name, nar, refs, "lib2.drv"))
            .collect::<Vec<_>>();
        trunk(db, &project, 1, &[("lib", "lib2.drv")], &refetched[..2]).await;
        for n in 2..=13 {
            let (app, drv) = (format!("app-{n}"), format!("app-{n}.drv"));
            trunk(
                db,
                &project,
                n,
                &[("lib", "lib2.drv"), ("app", &drv)],
                &[(&app, &app, &["libc"], &drv)],
            )
            .await;
        }
        // The evaluation of the tip failed.
        let failed = start_trunk(db, &project, 14).await;
        let end = "UPDATE sandbox_jobs SET status = 'failed' WHERE id = ?";
        execute(db, end, [failed.into()]).await;

        // The package that trunk no longer has, and the two builds before the last ten.
        let refused = clean_binary_cache(&project, 10, 2).await.err().unwrap();
        assert_eq!(refused.code, "cache_changed");
        assert!(is_cached(&project, "gone").await);
        let cleaned = clean_binary_cache(&project, 10, 3).await.unwrap();
        assert_eq!((cleaned.removed_nars, cleaned.kept_nars), (3, 13));
        for name in ["lib", "lib-dev", "libc", "app-4", "app-13"] {
            assert!(is_cached(&project, name).await, "{name}");
        }
        for (n, name) in [(0, "gone"), (2, "app-2"), (3, "app-3")] {
            assert!(!is_cached(&project, name).await, "{name}");
            // Nothing offers a package that is gone for a release.
            let commit = format!("{n:040x}");
            let builds = project.storage.read_builds(project.id, &commit);
            let builds = builds.await.unwrap();
            assert!(builds.iter().all(|build| build.attr == "lib"), "{name}");
        }
        assert_eq!(
            clean_binary_cache(&project, 10, 0)
                .await
                .unwrap()
                .removed_nars,
            0
        );
    }

    #[tokio::test]
    async fn cleaning_the_cache_during_builds_leaves_no_record_without_its_nar() {
        let f = ProjectFixture::new("alice/cache-race").await;
        let project = f.project().await;
        let db = &f.state.db;
        trunk(db, &project, 0, &[], &[]).await;
        let running = start_trunk(db, &project, 1).await;
        let refused = clean_binary_cache(&project, 1, i64::MAX).await.err();
        assert_eq!(refused.unwrap().code, "cache_busy");
        let end = "UPDATE sandbox_jobs SET status = 'error' WHERE id = ?";
        execute(db, end, [running.into()]).await;

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cleaner = tokio::spawn({
            let (project, done) = (project.clone(), done.clone());
            async move {
                let mut removed = 0;
                loop {
                    match clean_binary_cache(&project, 1, i64::MAX).await {
                        Ok(cleaned) => removed += cleaned.removed_nars,
                        Err(error) => assert_eq!(error.code, "cache_busy"),
                    }
                    if done.load(std::sync::atomic::Ordering::Relaxed) {
                        return removed;
                    }
                    // Without a pause, the builds never get SQLite's write lock.
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
            }
        });
        // Two versions take turns, so each build publishes paths that a cleanup just removed or is
        // about to.
        for n in 2..=25 {
            let app = format!("app-{}", n % 2);
            let (dev, dep, drv) = (
                format!("{app}-dev"),
                format!("{app}-dep"),
                format!("{app}.drv"),
            );
            let paths: [(&str, &str, &[&str], &str); 3] = [
                (&dep, &dep, &[], "dep.drv"),
                (&app, &app, &[&dep], &drv),
                (&dev, &dev, &[&app], &drv),
            ];
            trunk(db, &project, n, &[("app", &drv)], &paths).await;
            // Whatever the job recorded is there, and so is all that belongs to it.
            for name in [&app, &dev, &dep] {
                assert!(is_cached(&project, name).await, "{n}: {name}");
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(cleaner.await.unwrap() > 0);
        let dangling = db.query_one_raw(statement(
            "SELECT COUNT(*) FROM shelter_builds b WHERE NOT EXISTS (
                 SELECT 1 FROM shelter_nars n WHERE n.project_id = b.project_id
                 AND n.path_hash = substr(b.store_path, 12, 32) AND n.nar_hash = b.nar_hash)",
            [],
        ));
        let dangling: i64 = dangling
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap();
        assert_eq!(dangling, 0);
        let narinfos = db.query_all_raw(statement(
            "SELECT narinfo FROM shelter_nars WHERE project_id = ?",
            [project.id.as_bytes().to_vec().into()],
        ));
        for row in narinfos.await.unwrap() {
            let narinfo: String = row.try_get_by_index(0).unwrap();
            let hash = narinfo.split("NarHash: sha256:").nth(1).unwrap();
            let hash = hash.lines().next().unwrap();
            let nar = project.storage.read_nar(project.id, hash, None).await;
            assert!(nar.unwrap().is_some(), "{narinfo}");
        }
    }

    /// The guest leaves the references out of a large closure, so the view has those of the cache.
    #[tokio::test]
    async fn a_closure_without_references_gets_those_of_the_cache() {
        let f = ProjectFixture::new("alice/large").await;
        let project = f.project().await;
        let paths: [(&str, &str, &[&str], &str); 3] = [
            ("leaf", "leaf", &[], "leaf.drv"),
            ("mid", "mid", &["leaf"], "mid.drv"),
            ("root", "root", &["mid"], "root.drv"),
        ];
        publish_bundle(&project, export(&paths)).await;
        let closure: Vec<_> = (["leaf", "mid", "root"].iter())
            .map(|name| serde_json::json!({ "path": path_of(name), "narSize": 1 }))
            .collect();
        let json = serde_json::json!({
            "version": 1, "path": path_of("root"), "closure": closure, "selected": [],
        });
        // How many paths go with `mid` and `leaf`.
        let freed = async || {
            let view = closure_view(&project, &json.to_string()).await;
            let view = view.unwrap().unwrap();
            let entry = |name: &str| {
                let mut entries = view.entries.iter();
                entries.find(|entry| entry.path == path_of(name)).unwrap()
            };
            let leaf = entry("leaf");
            assert_eq!(leaf.why_path, ["root", "mid", "leaf"].map(path_of));
            assert_eq!(leaf.referenced_by, 1);
            [entry("mid").freed_paths, leaf.freed_paths]
        };
        assert_eq!(freed().await, [Some(2), Some(1)]);

        // What a path refers to that the cache doesn't have is unknown, so no number is certain.
        let leaf = path_of("leaf");
        let (hash, _) = nix_store::parse(&leaf).unwrap();
        execute(
            &f.state.db,
            "DELETE FROM shelter_nars WHERE path_hash = ?",
            [hash.into()],
        )
        .await;
        assert_eq!(freed().await, [None, None]);
    }

    #[tokio::test]
    async fn a_package_is_in_the_cache_only_with_all_its_outputs() {
        let f = ProjectFixture::new("alice/outputs").await;
        let project = f.project().await;
        let (app, lib) = (path_of("app.drv"), path_of("lib.drv"));
        let mut flake = manifest(&[(BUILD_SYSTEM, "app", &app), (BUILD_SYSTEM, "lib", &lib)]);
        let outputs = |names: &[(&str, &str)]| {
            let paths = names
                .iter()
                .map(|(name, path)| ((*name).to_owned(), Some(path_of(path))));
            paths.collect::<BTreeMap<_, _>>()
        };
        flake.drv_outputs = BTreeMap::from([
            (app.clone(), outputs(&[("out", "app")])),
            (lib.clone(), outputs(&[("dev", "lib-dev"), ("out", "lib")])),
        ]);
        let flake = parse_manifest(&serde_json::to_vec(&flake).unwrap()).unwrap();
        let job = Job {
            id: 1,
            project_id: project_id(&project),
            kind: JobKind::Trunk,
            commit_id: "01".into(),
            before_commit: None,
            proposal_id: None,
            proposal_number: None,
            target_system: BUILD_SYSTEM.into(),
            bookmark: None,
            effect_name: None,
            effect_trigger: None,
            effect_timeout_secs: None,
            effect_derivation: None,
            attempt: 1,
            earlier_attempts: 0,
        };
        execute(
            &f.state.db,
            "INSERT INTO sandbox_jobs (project_id, kind, job_key, commit_id, target_system, status)
             VALUES (?, 'trunk', '1', '01', ?, 'passed')",
            [job.project_id.as_str().into(), BUILD_SYSTEM.into()],
        )
        .await;
        let missing = async || {
            missing_from_cache(
                &f.state,
                (&project.storage, project.id),
                (&job).into(),
                &flake,
            )
            .await
            .unwrap()
        };
        let built = async || {
            let builds = project.storage.read_builds(project.id, "01").await.unwrap();
            let names = builds.into_iter().map(|build| build.attr);
            names.collect::<Vec<_>>()
        };
        assert_eq!(missing().await.len(), 2);
        // Only the export of `app` worked. It needs an output of `lib`.
        let paths: [(&str, &str, &[&str], &str); 2] = [
            ("app", "app", &["lib-dev"], "app.drv"),
            ("lib-dev", "lib-dev", &[], "lib.drv"),
        ];
        let (_, published) = publish_bundle(&project, export(&paths)).await;
        record_exports(
            (&project.storage, project.id),
            ("01", true),
            &flake,
            &[],
            &published,
        )
        .await
        .unwrap();
        assert_eq!(built().await, ["app"], "`dev` is not the package");
        assert_eq!(missing().await, std::slice::from_ref(&lib));

        // A job that was interrupted left no record of what it added. The cache has all of `lib` only
        // after this.
        let forget = async || {
            let sql = "DELETE FROM shelter_exports";
            f.state.db.execute_unprepared(sql).await.unwrap();
        };
        forget().await;
        assert_eq!(missing().await, std::slice::from_ref(&lib));
        let paths: [(&str, &str, &[&str], &str); 2] = [
            ("lib", "lib", &["libc"], "lib.drv"),
            ("libc", "libc", &[], "libc.drv"),
        ];
        publish_bundle(&project, export(&paths)).await;
        forget().await;
        project
            .storage
            .start_export(project.id, &lib, 1)
            .await
            .unwrap();
        assert!(missing().await.is_empty());
        // It is a build of the commit all the same, for a release to have.
        assert_eq!(built().await, ["app", "lib"]);
        // The job of an older commit fails to add it, and comes last.
        let late = BTreeMap::from([(&*lib, "no")]);
        project
            .storage
            .record_exports(project.id, &BTreeSet::new(), &late, 2)
            .await
            .unwrap();
        assert!(missing().await.is_empty());
        // But not without what it needs at run time.
        forget().await;
        let sql = format!(
            "DELETE FROM shelter_nars WHERE path_hash = '{}'",
            hash_of("libc")
        );
        f.state.db.execute_unprepared(&sql).await.unwrap();
        assert_eq!(missing().await, std::slice::from_ref(&lib));

        // What fails, or takes its job down, goes behind the others.
        project
            .storage
            .record_exports(
                project.id,
                &BTreeSet::new(),
                &BTreeMap::from([(&*lib, "no")]),
                1,
            )
            .await
            .unwrap();
        let sql = "UPDATE shelter_exports SET published = 0; DELETE FROM shelter_nars";
        f.state.db.execute_unprepared(sql).await.unwrap();
        assert_eq!(missing().await, [app.clone(), lib.clone()]);
        let sql = "UPDATE shelter_exports SET tries = 0, tried_at = 0";
        f.state.db.execute_unprepared(sql).await.unwrap();
        let first = missing().await.remove(0);
        project
            .storage
            .start_export(project.id, &first, 2)
            .await
            .unwrap();
        assert_eq!(missing().await[1], first);
    }

    /// A path that doesn't build the same twice, on two runners.
    #[tokio::test]
    async fn a_build_is_recorded_with_the_nar_that_the_cache_serves() {
        let f = ProjectFixture::new("alice/twice").await;
        let project = f.project().await;
        let db = &f.state.db;
        for (n, content) in ["first", "the second"].into_iter().enumerate() {
            let paths: [(&str, &str, &[&str], &str); 1] = [("app", content, &[], "app.drv")];
            trunk(db, &project, n, &[("app", "app.drv")], &paths).await;
            let commit = format!("{n:040x}");
            let builds = project.storage.read_builds(project.id, &commit);
            let build = builds.await.unwrap().pop().unwrap();
            assert_eq!(build.nar_hash, nix_cache::nar_hash(b"first"));
            assert_eq!(build.nar_size, 5);
            assert_eq!(
                build.nar_sha256,
                hex::encode(<sha2::Sha256 as sha2::Digest>::digest("first"))
            );
            let nar = project.storage.read_nar(project.id, &build.nar_hash, None);
            assert!(nar.await.unwrap().is_some());
        }
    }

    #[tokio::test]
    async fn closures_are_kept_for_a_limited_number_of_builds() {
        let f = ProjectFixture::new("alice/closures").await;
        let project = f.project().await;
        // Trunk built the package once, then proposals did, very often.
        start_trunk(&f.state.db, &project, 0).await;
        let snapshot = [("app".to_owned(), BUILD_SYSTEM.to_owned(), "{}".to_owned())];
        let limit = crate::server::cache_storage::MAX_CLOSURE_SNAPSHOTS;
        for n in 0..=limit + 1 {
            project
                .storage
                .record_closure_snapshots(project.id, &format!("{n:040x}"), &snapshot, n)
                .await
                .unwrap();
        }
        let kept = async |n: i64| {
            let commit = format!("{n:040x}");
            let read = project.storage.read_closure_snapshots(project.id, &commit);
            !read.await.unwrap().is_empty()
        };
        assert_eq!(
            [
                kept(0).await,
                kept(1).await,
                kept(2).await,
                kept(limit + 1).await
            ],
            [true, false, true, true]
        );
        // Outputs under ever new names are limited too, but not what trunk has.
        let manifest = manifest(&[(BUILD_SYSTEM, "app", &path_of("app.drv"))]);
        execute(
            &f.state.db,
            "UPDATE sandbox_jobs SET manifest = ?",
            [serde_json::to_string(&manifest).unwrap().into()],
        )
        .await;
        let many = crate::server::cache_storage::MAX_PROJECT_CLOSURE_SNAPSHOTS;
        let names: Vec<_> = (0..=many)
            .map(|n| {
                (
                    format!("name-{n}"),
                    BUILD_SYSTEM.to_owned(),
                    "{}".to_owned(),
                )
            })
            .collect();
        project
            .storage
            .record_closure_snapshots(project.id, "ff", &names, 10 * many)
            .await
            .unwrap();
        let rows = statement("SELECT count(*) FROM shelter_closure_snapshots", []);
        let rows = f.state.db.query_one_raw(rows).await.unwrap().unwrap();
        assert_eq!(rows.try_get_by_index::<i64>(0).unwrap(), many + 1);
        assert!(kept(0).await && !kept(limit).await);
        let trunk = project
            .storage
            .closure_commits(project.id, BUILD_SYSTEM, "app", 8);
        assert_eq!(trunk.await.unwrap(), [format!("{:040x}", 0)]);
    }
}
