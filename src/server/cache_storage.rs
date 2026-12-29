//! The records and NARs of the projects' Nix binary caches in the [`Storage`]: what trunk jobs built,
//! exported and tried to export, and the closure snapshots of their outputs. Also the NARs of the
//! projects' hosted sites, which the caches have no part in.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use tokio::io::{AsyncRead, AsyncReadExt as _};
use treat::assets::sqlx::{self, SqliteConnection};
use treat::assets::{AssetBytes, ByteRange};
use treat::sqlite::WriteTx;

use crate::server::ci_cache::blocking;
use crate::server::error::{ApiError, ApiResult};
use crate::server::nix_diff::parse_narinfo_references;
use crate::server::nix_store;
use crate::server::num::saturating_i64;
use crate::server::site_files::Index;
use crate::server::storage::{NARS, ProjectId, SITES, Storage, written};

/// How many closure snapshots of one output a project keeps, each at most 512 KiB.
pub const MAX_CLOSURE_SNAPSHOTS: i64 = 64;

/// How many a project keeps of all outputs together.
pub const MAX_PROJECT_CLOSURE_SNAPSHOTS: i64 = 1024;

/// How often a derivation may fail to get into the binary cache before the next jobs leave it alone, such
/// as one whose closure is too large.
const MAX_EXPORT_TRIES: i64 = 3;

/// The NARs of a project's sites and their indexes may have this many bytes together: 2 GiB.
pub const MAX_PROJECT_SITE_BYTES: i64 = 2 << 30;

/// A flake output a trunk CI build produced at a commit: its identity for a release manifest,
/// and the NAR the cache holds for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BuildArtifact {
    /// The flake output kind (`packages`).
    pub kind: String,
    /// The output's attribute name (`hello`).
    pub attr: String,
    pub system: String,
    pub store_path: String,
    /// The Nix base32 hash of the NAR, which names its `.nar` file in the cache.
    pub nar_hash: String,
    /// The hex SHA-256 of the NAR bytes: the checksum of a download.
    pub nar_sha256: String,
    pub nar_size: i64,
}

/// A NAR for [`Storage::put_nar`].
pub struct NewNar<'a> {
    /// The hash part of the store path: the `.narinfo` name Nix requests.
    pub path_hash: &'a str,
    /// The name of the `.nar` file that the narinfo's `URL:` points at.
    pub nar_hash: &'a str,
    /// The metadata, unsigned.
    pub narinfo: &'a str,
    /// The derivation that the path is an output of, if known.
    pub deriver: Option<&'a str>,
    pub body: &'a [u8],
}

/// What a cleanup of a binary cache keeps, with all that it references.
#[derive(Default)]
pub struct CacheRoots {
    /// The builds of these commits.
    pub commits: HashSet<String>,
    /// All outputs of these derivations.
    pub derivations: HashSet<String>,
    /// The newest build of each of these flake outputs: its kind, system, and attribute.
    pub outputs: HashSet<(String, String, String)>,
    pub paths: HashSet<String>,
}

/// A derivation whose outputs a binary cache has with their closures, although no job recorded that, and the
/// narinfo and the asset ID of each of these paths.
pub type HeldExport = (String, Vec<(String, String)>);

/// What a binary cache has: the narinfo and the asset ID of each path, by its hash part.
struct HeldPaths(HashMap<String, (String, String)>);

impl HeldPaths {
    async fn read(tx: &mut SqliteConnection, project: ProjectId) -> ApiResult<Self> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT path_hash, narinfo, nar_id FROM shelter_nars WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(tx)
        .await?;
        Ok(Self(
            rows.into_iter()
                .map(|(hash, narinfo, nar)| (hash, (narinfo, nar)))
                .collect(),
        ))
    }

    /// `paths` and everything they need at run time, if it has all of that.
    fn closures(&self, paths: &[String]) -> Option<Vec<(String, String)>> {
        let hash = |path: &String| nix_store::parse(path).map(|(hash, _)| hash.to_owned());
        let mut pending = paths.iter().map(hash).collect::<Option<Vec<_>>>()?;
        let mut seen: HashSet<String> = pending.iter().cloned().collect();
        let mut found = Vec::new();
        while let Some(path) = pending.pop() {
            let entry = self.0.get(&path)?;
            let references = parse_narinfo_references(&entry.0);
            pending.extend(
                references
                    .iter()
                    .filter_map(hash)
                    .filter(|path| seen.insert(path.clone())),
            );
            found.push(entry.clone());
        }
        Some(found)
    }
}

pub struct CacheCleanup {
    /// The path hash and the asset ID of each NAR to remove.
    pub remove: Vec<(String, String)>,
    /// How many NARs stay.
    pub kept: usize,
}

impl Storage {
    /// Stores a validated NAR and its `.narinfo` in the project's binary cache, unless the cache has
    /// one for the store path already. Gives the `.narinfo` and the asset ID of the NAR that it
    /// holds then. The NAR bytes are referenced from the asset service, so the collection keeps them
    /// until [`Self::clean_cache`] or the end of the project.
    pub async fn put_nar(
        &self,
        project: ProjectId,
        nar: NewNar<'_>,
        now: i64,
    ) -> ApiResult<(String, String)> {
        let namespace = project.namespace();
        let id = self.put(&namespace, nar.body).await?;
        let mut tx = self.queue.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO shelter_nars (project_id, path_hash, nar_hash, narinfo, nar_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(project.as_bytes())
        .bind(nar.path_hash)
        .bind(nar.nar_hash)
        .bind(nar.narinfo)
        .bind(id.to_string())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?
        .rows_affected();
        if inserted == 1 {
            self.assets
                .reference(&mut tx, &namespace, &id, NARS)
                .await?;
        }
        if let Some(derivation) = nar.deriver {
            sqlx::query(
                "INSERT INTO shelter_nar_derivers (project_id, path_hash, derivation) \
                 VALUES (?, ?, ?) ON CONFLICT DO NOTHING",
            )
            .bind(project.as_bytes())
            .bind(nar.path_hash)
            .bind(derivation)
            .execute(&mut *tx)
            .await?;
        }
        let held = sqlx::query_as(
            "SELECT narinfo, nar_id FROM shelter_nars WHERE project_id = ? AND path_hash = ?",
        )
        .bind(project.as_bytes())
        .bind(nar.path_hash)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(held)
    }

    /// The unsigned `.narinfo` of the store path with prefix `path_hash`: its text and the asset ID
    /// of its NAR. `None` if the cache has no such path.
    pub async fn read_narinfo(
        &self,
        project: ProjectId,
        path_hash: &str,
    ) -> ApiResult<Option<(String, String)>> {
        let row: Option<(String, String)> = sqlx::query_as(
            "SELECT narinfo, nar_id FROM shelter_nars WHERE project_id = ? AND path_hash = ?",
        )
        .bind(project.as_bytes())
        .bind(path_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// The unsigned `.narinfo`s of the store paths with the prefixes `path_hashes` that the cache has, by
    /// prefix.
    pub async fn read_narinfos(
        &self,
        project: ProjectId,
        path_hashes: &[&str],
    ) -> ApiResult<HashMap<String, String>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT path_hash, narinfo FROM shelter_nars
             WHERE project_id = ? AND path_hash IN (SELECT value FROM json_each(?))",
        )
        .bind(project.as_bytes())
        .bind(serde_json::json!(path_hashes).to_string())
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Opens the NAR bytes named `nar_hash` in the project's cache with `range`. `None` if the
    /// cache has no NAR with that hash.
    pub async fn read_nar(
        &self,
        project: ProjectId,
        nar_hash: &str,
        range: Option<ByteRange>,
    ) -> ApiResult<Option<AssetBytes>> {
        let nar_id: Option<String> = sqlx::query_scalar(
            "SELECT nar_id FROM shelter_nars WHERE project_id = ? AND nar_hash = ? LIMIT 1",
        )
        .bind(project.as_bytes())
        .bind(nar_hash)
        .fetch_optional(&self.pool)
        .await?;
        match nar_id {
            Some(id) => self.read_asset(project, &id, NARS, range).await,
            None => Ok(None),
        }
    }

    /// Records the flake outputs a trunk build of `commit` produced, replacing earlier records of
    /// the same outputs. The others of the commit stay: each system has a job of its own. A build
    /// whose NAR the cache doesn't hold is not recorded. A release pins them by commit, system and
    /// attribute, so a later build of another commit never becomes this one's artifact.
    pub async fn record_builds(
        &self,
        project: ProjectId,
        commit: &str,
        builds: &[BuildArtifact],
        now: i64,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        for build in builds {
            sqlx::query(
                "INSERT INTO shelter_builds (project_id, commit_id, kind, attr, system, store_path, \
                 nar_hash, nar_sha256, nar_size, created_at) \
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10 WHERE EXISTS (\
                     SELECT 1 FROM shelter_nars WHERE project_id = ?1 \
                     AND path_hash = substr(?6, 12, 32) AND nar_hash = ?7) \
                 ON CONFLICT (project_id, commit_id, kind, system, attr) DO UPDATE SET \
                 store_path = excluded.store_path, nar_hash = excluded.nar_hash, \
                 nar_sha256 = excluded.nar_sha256, nar_size = excluded.nar_size, \
                 created_at = excluded.created_at",
            )
            .bind(project.as_bytes())
            .bind(commit)
            .bind(&build.kind)
            .bind(&build.attr)
            .bind(&build.system)
            .bind(&build.store_path)
            .bind(&build.nar_hash)
            .bind(&build.nar_sha256)
            .bind(build.nar_size)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|err| written(err, project))?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// The package artifacts a trunk build of `commit` produced, ordered by attribute.
    pub async fn read_builds(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<Vec<BuildArtifact>> {
        let mut builds = self.read_all_builds(project, commit).await?;
        builds.retain(|build| build.kind == "packages");
        Ok(builds)
    }

    /// Like [`Self::read_builds`], with the default dev shells.
    pub async fn read_all_builds(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<Vec<BuildArtifact>> {
        let rows: Vec<(String, String, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT kind, attr, system, store_path, nar_hash, nar_sha256, nar_size FROM \
             shelter_builds WHERE project_id = ? AND commit_id = ? ORDER BY attr, system",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(
                |(kind, attr, system, store_path, nar_hash, nar_sha256, nar_size)| BuildArtifact {
                    kind,
                    attr,
                    system,
                    store_path,
                    nar_hash,
                    nar_sha256,
                    nar_size,
                },
            )
            .collect())
    }

    /// What [`Self::clean_cache`] would remove from the binary cache of `project`: all that `roots`
    /// doesn't name and that nothing it names needs at run time.
    pub async fn plan_cache_cleanup(
        tx: &mut SqliteConnection,
        project: ProjectId,
        roots: &CacheRoots,
    ) -> ApiResult<CacheCleanup> {
        let HeldPaths(nars) = HeldPaths::read(tx, project).await?;
        let derivers: Vec<(String, String)> = sqlx::query_as(
            "SELECT path_hash, derivation FROM shelter_nar_derivers WHERE project_id = ?",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;
        let builds: Vec<(String, String, String, String, String)> = sqlx::query_as(
            "SELECT commit_id, kind, system, attr, store_path FROM shelter_builds \
             WHERE project_id = ? ORDER BY created_at DESC",
        )
        .bind(project.as_bytes())
        .fetch_all(&mut *tx)
        .await?;

        let path_hash = |path: &str| nix_store::parse(path).map(|(hash, _)| hash.to_owned());
        let mut kept: HashSet<String> = roots
            .paths
            .iter()
            .filter_map(|path| path_hash(path))
            .collect();
        let mut newest = HashSet::new();
        for (commit, kind, system, attr, store_path) in builds {
            let output = (kind, system, attr);
            // The first one of an output is its newest.
            let wanted = !newest.contains(&output) && roots.outputs.contains(&output);
            newest.insert(output);
            if wanted || roots.commits.contains(&commit) {
                kept.extend(path_hash(&store_path));
            }
        }
        // A build names one output of its derivation. The others belong to it.
        let derivations: HashSet<&str> = derivers
            .iter()
            .filter(|(path, derivation)| {
                kept.contains(path) || roots.derivations.contains(derivation)
            })
            .map(|(_, derivation)| derivation.as_str())
            .collect();
        kept.extend(
            derivers
                .iter()
                .filter(|(_, derivation)| derivations.contains(derivation.as_str()))
                .map(|(path, _)| path.clone()),
        );

        let mut pending: Vec<String> = kept.iter().cloned().collect();
        while let Some(path) = pending.pop() {
            let Some((narinfo, _)) = nars.get(&path) else {
                continue;
            };
            for reference in parse_narinfo_references(narinfo) {
                if let Some(hash) = path_hash(&reference)
                    && kept.insert(hash.clone())
                {
                    pending.push(hash);
                }
            }
        }
        let total = nars.len();
        let remove: Vec<(String, String)> = nars
            .into_iter()
            .filter(|(hash, _)| !kept.contains(hash))
            .map(|(hash, (_, nar_id))| (hash, nar_id))
            .collect();
        Ok(CacheCleanup {
            kept: total - remove.len(),
            remove,
        })
    }

    /// Removes what `cleanup`, planned in `tx`, says from the binary cache of `project`, with the
    /// records of the builds that it was. The asset collection then removes the bytes.
    pub async fn clean_cache(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        cleanup: &CacheCleanup,
    ) -> ApiResult<()> {
        let paths: Vec<&str> = cleanup
            .remove
            .iter()
            .map(|(hash, _)| hash.as_str())
            .collect();
        let paths = serde_json::to_string(&paths).map_err(ApiError::internal)?;
        for delete in [
            // Trunk may name one of them again.
            "DELETE FROM shelter_exports WHERE project_id = ?1 AND derivation IN (\
                 SELECT derivation FROM shelter_nar_derivers WHERE project_id = ?1 \
                 AND path_hash IN (SELECT value FROM json_each(?2)))",
            "DELETE FROM shelter_nars WHERE project_id = ? \
             AND path_hash IN (SELECT value FROM json_each(?))",
            "DELETE FROM shelter_nar_derivers WHERE project_id = ? \
             AND path_hash IN (SELECT value FROM json_each(?))",
        ] {
            sqlx::query(delete)
                .bind(project.as_bytes())
                .bind(&paths)
                .execute(&mut **tx)
                .await?;
        }
        sqlx::query(
            "DELETE FROM shelter_builds AS b WHERE project_id = ? AND NOT EXISTS (\
                 SELECT 1 FROM shelter_nars n WHERE n.project_id = b.project_id \
                 AND n.path_hash = substr(b.store_path, 12, 32))",
        )
        .bind(project.as_bytes())
        .execute(&mut **tx)
        .await?;
        // Two store paths can have the same bytes.
        let held: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT nar_id FROM shelter_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&mut **tx)
                .await?;
        let held: HashSet<&str> = held.iter().map(String::as_str).collect();
        let removed: HashSet<&str> = cleanup.remove.iter().map(|(_, id)| id.as_str()).collect();
        for id in removed.difference(&held) {
            self.unreference(tx, project, id, NARS).await?;
        }
        Ok(())
    }

    /// Those of the derivations `wanted` that the binary cache of `project` lacks and that no longer
    /// failed too often, in the order to try them: the ones with the fewest failed tries first, and of
    /// these the ones that waited longest, so that slow ones don't hold up the others.
    ///
    /// `wanted` has the store paths of all outputs of each derivation, if known. A job that was interrupted
    /// recorded nothing of what it added. A derivation that the cache holds with all outputs and their
    /// closures is given apart, for the caller to record.
    pub async fn missing_exports(
        &self,
        project: ProjectId,
        wanted: &BTreeMap<String, Option<Vec<String>>>,
    ) -> ApiResult<(Vec<String>, Vec<HeldExport>)> {
        let mut tx = self.pool.begin().await?;
        let names: Vec<&String> = wanted.keys().collect();
        let known: Vec<(String, Option<bool>, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT wanted.value, e.published, e.tries, e.tried_at \
             FROM json_each(?2) wanted LEFT JOIN shelter_exports e \
                 ON e.project_id = ?1 AND e.derivation = wanted.value",
        )
        .bind(project.as_bytes())
        .bind(serde_json::to_string(&names).map_err(ApiError::internal)?)
        .fetch_all(&mut *tx)
        .await?;
        let mut missing: Vec<(i64, i64, String)> = Vec::new();
        let mut unrecorded = Vec::new();
        let mut held: Option<HeldPaths> = None;
        for (derivation, published, tries, tried_at) in known {
            if published == Some(true) {
                continue;
            }
            if let Some(outputs) = wanted.get(&derivation).and_then(Option::as_ref) {
                let held = match &mut held {
                    Some(held) => held,
                    None => held.insert(HeldPaths::read(&mut tx, project).await?),
                };
                if let Some(paths) = held.closures(outputs) {
                    unrecorded.push((derivation, paths));
                    continue;
                }
            }
            let tries = tries.unwrap_or(0);
            if tries < MAX_EXPORT_TRIES {
                missing.push((tries, tried_at.unwrap_or(0), derivation));
            }
        }
        missing.sort_unstable();
        let missing = missing.into_iter().map(|(_, _, drv)| drv).collect();
        Ok((missing, unrecorded))
    }

    /// Records that a job starts with `derivation`.
    pub async fn start_export(
        &self,
        project: ProjectId,
        derivation: &str,
        now: i64,
    ) -> ApiResult<()> {
        let started = sqlx::query(
            "INSERT INTO shelter_exports (project_id, derivation, tried_at) VALUES (?, ?, ?) \
             ON CONFLICT DO UPDATE SET tried_at = excluded.tried_at",
        )
        .bind(project.as_bytes())
        .bind(derivation)
        .bind(now);
        self.write(project, started).await
    }

    /// Records that the cache now holds `published` completely, and that an attempt to add each of
    /// `failed` came to nothing, and why. What another job published meanwhile stays published.
    pub async fn record_exports(
        &self,
        project: ProjectId,
        published: &BTreeSet<&str>,
        failed: &BTreeMap<&str, &str>,
        now: i64,
    ) -> ApiResult<()> {
        let mut tx = self.queue.begin().await?;
        for (derivations, sql) in [
            (
                serde_json::to_string(published),
                "INSERT INTO shelter_exports (project_id, derivation, published, tried_at) \
                 SELECT ?1, value, 1, ?3 FROM json_each(?2) WHERE true \
                 ON CONFLICT DO UPDATE SET published = 1, tries = 0, error = NULL",
            ),
            (
                serde_json::to_string(failed),
                "INSERT INTO shelter_exports (project_id, derivation, tries, tried_at, error) \
                 SELECT ?1, key, 1, ?3, value FROM json_each(?2) WHERE true \
                 ON CONFLICT DO UPDATE SET tries = tries + 1, \
                     tried_at = excluded.tried_at, error = excluded.error WHERE published = 0",
            ),
        ] {
            sqlx::query(sql)
                .bind(project.as_bytes())
                .bind(derivations.map_err(ApiError::internal)?)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|err| written(err, project))?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Why each of `derivations` that the binary cache of `project` lacks failed when a job last tried to
    /// add it.
    pub async fn export_errors(
        &self,
        project: ProjectId,
        derivations: &BTreeSet<&str>,
    ) -> ApiResult<HashMap<String, String>> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT derivation, error FROM shelter_exports \
             WHERE project_id = ? AND published = 0 AND error IS NOT NULL \
             AND derivation IN (SELECT value FROM json_each(?))",
        )
        .bind(project.as_bytes())
        .bind(serde_json::to_string(derivations).map_err(ApiError::internal)?)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows.into_iter().collect())
    }

    /// Lets the next jobs of `project` try again what others failed to add to the cache.
    pub async fn retry_exports(&self, project: ProjectId) -> ApiResult<()> {
        let retried = sqlx::query(
            "UPDATE shelter_exports SET tries = 0 WHERE project_id = ? AND published = 0",
        )
        .bind(project.as_bytes());
        self.write(project, retried).await
    }

    /// The latest `limit` commits of `project` that trunk jobs recorded builds of.
    pub async fn recent_build_commits(
        tx: &mut SqliteConnection,
        project: ProjectId,
        limit: i64,
    ) -> ApiResult<Vec<String>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT commit_id FROM shelter_builds WHERE project_id = ? \
             GROUP BY commit_id ORDER BY MAX(created_at) DESC LIMIT ?",
        )
        .bind(project.as_bytes())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
        Ok(rows)
    }

    /// Reads binary-cache summary counts and the most recently published trunk package builds.
    pub async fn read_cache_summary(
        &self,
        project: ProjectId,
        recent_limit: i64,
    ) -> ApiResult<(
        i64,
        i64,
        i64,
        Vec<(String, String, String, String, i64, i64)>,
    )> {
        let (nar_count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM shelter_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_one(&self.pool)
                .await?;
        let (build_count, builds_bytes): (i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), COALESCE(SUM(nar_size), 0) FROM shelter_builds \
             WHERE project_id = ? AND kind = 'packages'",
        )
        .bind(project.as_bytes())
        .fetch_one(&self.pool)
        .await?;
        let recent: Vec<(String, String, String, String, i64, i64)> = sqlx::query_as(
            "SELECT commit_id, attr, system, store_path, nar_size, created_at \
             FROM shelter_builds WHERE project_id = ? AND kind = 'packages' \
             ORDER BY created_at DESC, attr ASC LIMIT ?",
        )
        .bind(project.as_bytes())
        .bind(recent_limit)
        .fetch_all(&self.pool)
        .await?;
        Ok((nar_count, build_count, builds_bytes, recent))
    }

    /// Records `dix` v1 JSON closure snapshots for the package outputs built at `commit`. Of each
    /// output, the newest [`MAX_CLOSURE_SNAPSHOTS`] stay, the newest of trunk, and those of releases. Of all
    /// together the newest [`MAX_PROJECT_CLOSURE_SNAPSHOTS`] stay, with the same exceptions, for the
    /// outputs that trunk still has.
    pub async fn record_closure_snapshots(
        &self,
        project: ProjectId,
        commit: &str,
        snapshots: &[(String, String, String)],
        now: i64,
    ) -> ApiResult<()> {
        if snapshots.is_empty() {
            return Ok(());
        }
        let mut tx = self.queue.begin().await?;
        for (attr, system, snapshot_json) in snapshots {
            sqlx::query(
                "INSERT INTO shelter_closure_snapshots (project_id, commit_id, attr, system, \
                 snapshot_json, created_at) VALUES (?, ?, ?, ?, ?, ?) \
                 ON CONFLICT (project_id, commit_id, system, attr) \
                 DO UPDATE SET snapshot_json = excluded.snapshot_json, created_at = excluded.created_at",
            )
            .bind(project.as_bytes())
            .bind(commit)
            .bind(attr)
            .bind(system)
            .bind(snapshot_json)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|err| written(err, project))?;
            // A release shows how its packages changed since the one before, and an unchanged
            // package has the closure of the last trunk job that built it.
            sqlx::query(
                "WITH recorded AS (
                     SELECT s.commit_id, s.created_at,
                         EXISTS (SELECT 1 FROM sandbox_jobs j WHERE j.project_id = ?4
                                 AND j.commit_id = s.commit_id AND j.kind = 'trunk') AS trunk
                     FROM shelter_closure_snapshots s
                     WHERE s.project_id = ?1 AND s.system = ?2 AND s.attr = ?3)
                 DELETE FROM shelter_closure_snapshots
                 WHERE project_id = ?1 AND system = ?2 AND attr = ?3
                     AND commit_id NOT IN
                         (SELECT commit_id FROM recorded ORDER BY created_at DESC LIMIT ?5)
                     AND commit_id NOT IN (SELECT commit_id FROM recorded WHERE trunk
                                           ORDER BY created_at DESC LIMIT 1)
                     AND commit_id NOT IN (SELECT commit_id FROM releases
                                           WHERE project_id = ?4 AND commit_id IS NOT NULL)",
            )
            .bind(project.as_bytes())
            .bind(system)
            .bind(attr)
            .bind(project.row_id())
            .bind(MAX_CLOSURE_SNAPSHOTS)
            .execute(&mut *tx)
            .await?;
        }
        // Outputs come and go under ever new names. Those that trunk has now keep their newest closure.
        sqlx::query(
            "WITH extra AS MATERIALIZED (
                 SELECT system, attr, commit_id FROM shelter_closure_snapshots
                 WHERE project_id = ?1 ORDER BY created_at DESC, commit_id, system, attr
                 LIMIT -1 OFFSET ?3),
             trunk AS MATERIALIZED (
                 SELECT output.value ->> '$.system' AS system,
                     CASE output.value ->> '$.kind' WHEN 'devShells' THEN 'devShells.' ELSE '' END
                         || (output.value ->> '$.name') AS attr
                 FROM (SELECT max(id) AS id FROM sandbox_jobs
                       WHERE project_id = ?2 AND kind = 'trunk' AND manifest IS NOT NULL
                           AND EXISTS (SELECT 1 FROM extra)
                       GROUP BY target_system) newest
                     CROSS JOIN sandbox_jobs j ON j.id = newest.id
                     CROSS JOIN json_each(j.manifest, '$.outputs') output
                 WHERE output.value ->> '$.kind' IN ('packages', 'devShells'))
             DELETE FROM shelter_closure_snapshots AS s
             WHERE project_id = ?1 AND (system, attr, commit_id) IN extra
                 AND commit_id NOT IN (SELECT commit_id FROM releases
                                       WHERE project_id = ?2 AND commit_id IS NOT NULL)
                 AND NOT ((system, attr) IN trunk AND commit_id = (
                     SELECT n.commit_id FROM shelter_closure_snapshots n
                     WHERE n.project_id = ?1 AND n.system = s.system AND n.attr = s.attr
                         AND EXISTS (SELECT 1 FROM sandbox_jobs j WHERE j.project_id = ?2
                                     AND j.commit_id = n.commit_id AND j.kind = 'trunk')
                     ORDER BY n.created_at DESC LIMIT 1))",
        )
        .bind(project.as_bytes())
        .bind(project.row_id())
        .bind(MAX_PROJECT_CLOSURE_SNAPSHOTS)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// All stored closure snapshots for `commit`, keyed by `(system, attr)`.
    pub async fn read_closure_snapshots(
        &self,
        project: ProjectId,
        commit: &str,
    ) -> ApiResult<std::collections::BTreeMap<(String, String), String>> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT system, attr, snapshot_json FROM shelter_closure_snapshots \
             WHERE project_id = ? AND commit_id = ? ORDER BY system, attr",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|(system, attr, json)| ((system, attr), json))
            .collect())
    }

    /// Stored closure snapshot JSON for one `(system, attr)` at `commit`.
    pub async fn read_closure_snapshot(
        &self,
        project: ProjectId,
        commit: &str,
        system: &str,
        attr: &str,
    ) -> ApiResult<Option<String>> {
        let row: Option<String> = sqlx::query_scalar(
            "SELECT snapshot_json FROM shelter_closure_snapshots \
             WHERE project_id = ? AND commit_id = ? AND system = ? AND attr = ?",
        )
        .bind(project.as_bytes())
        .bind(commit)
        .bind(system)
        .bind(attr)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// The commits that recorded a closure snapshot for `(system, attr)`, newest first, of those that
    /// a trunk job built.
    pub async fn closure_commits(
        &self,
        project: ProjectId,
        system: &str,
        attr: &str,
        limit: i64,
    ) -> ApiResult<Vec<String>> {
        Ok(sqlx::query_scalar(
            "SELECT commit_id FROM shelter_closure_snapshots s \
             WHERE project_id = ?1 AND system = ?2 AND attr = ?3 AND EXISTS ( \
                 SELECT 1 FROM sandbox_jobs j \
                 WHERE j.project_id = ?5 AND j.commit_id = s.commit_id AND j.kind = 'trunk') \
             ORDER BY created_at DESC LIMIT ?4",
        )
        .bind(project.as_bytes())
        .bind(system)
        .bind(attr)
        .bind(limit)
        .bind(project.row_id())
        .fetch_all(&self.pool)
        .await?)
    }

    /// Stores the NAR of a site, which has the files `index`. Fails unless it has exactly `size` bytes.
    /// Gives its asset ID, and the open transaction that lists it, for the caller to record its
    /// deployment in: a [`Self::trim_sites`] in between would remove it. Until that transaction ends, a
    /// write on any other connection waits for it.
    pub async fn put_site(
        &self,
        project: ProjectId,
        nar: impl AsyncRead + Unpin,
        size: u64,
        index: &Index,
    ) -> ApiResult<(WriteTx, String)> {
        let files = serde_json::to_string(index).map_err(ApiError::internal)?;
        self.put_deployed(project, nar, size, files).await
    }

    /// [`Self::put_site`] for an app: `closure` is what [`compress`](crate::server::site_apps::compress) gave.
    pub async fn put_app(
        &self,
        project: ProjectId,
        closure: impl AsyncRead + Unpin,
        size: u64,
    ) -> ApiResult<(WriteTx, String)> {
        self.put_deployed(project, closure, size, "{}".to_owned())
            .await
    }

    async fn put_deployed(
        &self,
        project: ProjectId,
        body: impl AsyncRead + Unpin,
        size: u64,
        files: String,
    ) -> ApiResult<(WriteTx, String)> {
        let namespace = project.namespace();
        let mut body = body.take(size.saturating_add(1));
        let id = self.put(&namespace, &mut body).await?;
        if body.limit() != 1 {
            return Err(ApiError::internal(format!(
                "a site or app doesn't have the {size} bytes that it should"
            )));
        }
        let nar_id = id.to_string();
        let mut tx = self.queue.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO shelter_site_nars (project_id, nar_id, size, files) VALUES (?, ?, ?, ?) \
             ON CONFLICT DO NOTHING",
        )
        .bind(project.as_bytes())
        .bind(&nar_id)
        .bind(saturating_i64(size.saturating_add(files.len() as u64)))
        .bind(files)
        .execute(&mut *tx)
        .await
        .map_err(|err| written(err, project))?
        .rows_affected();
        if inserted == 1 {
            self.assets
                .reference(&mut tx, &namespace, &id, SITES)
                .await?;
        }
        Ok((tx, nar_id))
    }

    /// The files of the site in the NAR `nar_id`. `None` if the project has no such site.
    pub async fn site_index(&self, project: ProjectId, nar_id: &str) -> ApiResult<Option<Index>> {
        let files: Option<String> = sqlx::query_scalar(
            "SELECT files FROM shelter_site_nars WHERE project_id = ? AND nar_id = ?",
        )
        .bind(project.as_bytes())
        .bind(nar_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(files) = files else {
            return Ok(None);
        };
        Ok(Some(
            blocking(move || Ok(serde_json::from_str(&files)?)).await?,
        ))
    }

    /// Keeps the NARs `wanted` of the project's sites, the most important first, up to the first one
    /// that no longer fits into [`MAX_PROJECT_SITE_BYTES`]. Removes all its others, and gives their
    /// asset IDs, for the caller to delete the deployments that had them.
    ///
    /// Read `wanted` in this same `tx`, with the NARs of all deployments, also the `pending` ones: any
    /// other that a job stored meanwhile loses its bytes.
    pub async fn trim_sites(
        &self,
        tx: &mut WriteTx,
        project: ProjectId,
        wanted: &[&str],
    ) -> ApiResult<HashSet<String>> {
        let rows: Vec<(String, i64)> =
            sqlx::query_as("SELECT nar_id, size FROM shelter_site_nars WHERE project_id = ?")
                .bind(project.as_bytes())
                .fetch_all(&mut **tx)
                .await?;
        let sizes: HashMap<&str, i64> = rows.iter().map(|(id, size)| (&**id, *size)).collect();
        let mut kept = HashSet::new();
        let mut total = 0i64;
        for id in wanted {
            // Several deployments can have the same bytes.
            if kept.contains(id) {
                continue;
            }
            total = total.saturating_add(sizes.get(id).copied().unwrap_or(0));
            if total > MAX_PROJECT_SITE_BYTES {
                break;
            }
            kept.insert(*id);
        }
        let mut removed = HashSet::new();
        for (id, _) in &rows {
            if kept.contains(&**id) {
                continue;
            }
            sqlx::query("DELETE FROM shelter_site_nars WHERE project_id = ? AND nar_id = ?")
                .bind(project.as_bytes())
                .bind(id)
                .execute(&mut **tx)
                .await?;
            self.unreference(tx, project, id, SITES).await?;
            removed.insert(id.clone());
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use futures::TryStreamExt as _;

    use super::*;
    use crate::server::nar::testing::{directory, file, nar};
    use crate::server::nix_cache::{self, Entry, Export};
    use crate::server::site_files::Answer;
    use crate::server::storage::pieces;
    use crate::tests::execute;
    use crate::tests::fixture::ProjectFixture;

    const STORE_PATH: &str = "/nix/store/754mnxiiif3q5jm5qvczm0a0d50bp9zf-site";

    async fn store(storage: &Storage, project: ProjectId, nar: &[u8]) -> String {
        let size = nar.len() as u64;
        let index = Index::read(nar, size, STORE_PATH, "site").unwrap();
        let (tx, id) = storage.put_site(project, nar, size, &index).await.unwrap();
        tx.commit().await.unwrap();
        id
    }

    /// The file that the site in `nar_id` has for `path`, if the site is there.
    async fn read(
        storage: &Storage,
        project: ProjectId,
        nar_id: &str,
        path: &str,
    ) -> Option<Vec<u8>> {
        let index = storage.site_index(project, nar_id).await.unwrap()?;
        let Answer::File(file) = index.lookup(path, false) else {
            panic!("{path} is no file");
        };
        let range = ByteRange::Closed(file.offset, file.offset + file.size - 1);
        let read = storage.read_asset(project, nar_id, SITES, Some(range));
        let pieces: Vec<_> = pieces(read.await.unwrap()?).try_collect().await.unwrap();
        Some(pieces.concat())
    }

    #[tokio::test]
    async fn sites_and_the_binary_cache_leave_each_other_alone() {
        let f = ProjectFixture::new("alice/site").await;
        let project = f.project().await;
        let (storage, id) = (&project.storage, project.id);
        let page = "a page\n".repeat(20_000);
        let nar = nar(directory(&[
            ("a.txt", file(b"other")),
            ("index.html", file(page.as_bytes())),
        ]));
        let export = Export {
            nar_hash: nix_cache::nar_hash(&nar),
            store_path: STORE_PATH.into(),
            nar_size: nar.len() as u64,
            references: Vec::new(),
            deriver: None,
        };
        let publish = async || {
            let entry = Entry::new(export.clone(), nar.clone()).unwrap();
            nix_cache::publish(storage, id, &entry).await.unwrap();
        };
        let is_cached = async || {
            let read = storage.read_nar(id, &export.nar_hash, None).await;
            read.unwrap().is_some()
        };

        publish().await;
        let site = store(storage, id, &nar).await;
        assert_eq!(store(storage, id, &nar).await, site);
        let mut tx = storage.write_tx().await.unwrap();
        let roots = CacheRoots::default();
        let cleanup = Storage::plan_cache_cleanup(&mut tx, id, &roots).await;
        let cleanup = cleanup.unwrap();
        assert_eq!(cleanup.remove.len(), 1);
        storage.clean_cache(&mut tx, id, &cleanup).await.unwrap();
        tx.commit().await.unwrap();
        assert!(!is_cached().await);
        let served = read(storage, id, &site, "/").await;
        assert_eq!(served.as_deref(), Some(page.as_bytes()));

        publish().await;
        let mut tx = storage.write_tx().await.unwrap();
        let removed = storage.trim_sites(&mut tx, id, &[]).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(removed, HashSet::from([site.clone()]));
        assert_eq!(read(storage, id, &site, "/").await, None);
        let asset = storage.read_asset(id, &site, SITES, None).await;
        assert!(asset.unwrap().is_none());
        assert!(is_cached().await);

        // A deleted project leaves nothing that keeps the bytes.
        store(storage, id, &nar).await;
        assert_eq!(storage.delete_project(id).await.unwrap().len(), 1);
        let left = "SELECT (SELECT count(*) FROM shelter_site_nars) \
             + (SELECT count(*) FROM treat_asset_references WHERE namespace = ?)";
        let left: i64 = sqlx::query_scalar(left)
            .bind(hex::encode(id.as_bytes()))
            .fetch_one(storage.pool())
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[tokio::test]
    async fn a_site_counts_with_its_index_and_must_have_its_size() {
        let f = ProjectFixture::new("alice/size").await;
        let project = f.project().await;
        let (storage, id) = (&project.storage, project.id);
        // JSON writes each such byte as six.
        let name = "\u{1}".repeat(250);
        let nar = nar(directory(&[(name, file(b"x"))]));
        let size = nar.len() as u64;
        let index = Index::read(&*nar, size, STORE_PATH, "site").unwrap();
        for wrong in [size - 1, size + 1] {
            let stored = storage.put_site(id, &*nar, wrong, &index).await;
            assert!(stored.is_err(), "{wrong}");
        }
        store(storage, id, &nar).await;
        let counted = "SELECT size, length(CAST(files AS BLOB)) FROM shelter_site_nars";
        let counted: Vec<(i64, i64)> = sqlx::query_as(counted)
            .fetch_all(storage.pool())
            .await
            .unwrap();
        let [(counted, files)] = counted[..] else {
            panic!("not one site: {counted:?}");
        };
        assert!(files > 6 * 250);
        assert_eq!(counted, saturating_i64(size) + files);
    }

    /// SQLite reads all of a row to compare keys in a table `WITHOUT ROWID`, and up to the last column
    /// that it needs in others.
    #[tokio::test]
    async fn searches_do_not_read_the_large_columns() {
        let f = ProjectFixture::new("alice/tables").await;
        let project = f.project().await;
        for (table, large) in [
            ("shelter_site_nars", "files"),
            ("shelter_closure_snapshots", "snapshot_json"),
        ] {
            let shape = "SELECT wr, (SELECT name FROM pragma_table_info(?1) ORDER BY cid DESC LIMIT 1) \
                 FROM pragma_table_list WHERE name = ?1";
            let shape: (bool, String) = sqlx::query_as(shape)
                .bind(table)
                .fetch_one(project.storage.pool())
                .await
                .unwrap();
            assert_eq!(shape, (false, large.to_owned()), "{table}");
        }
    }

    #[tokio::test]
    async fn the_least_important_sites_go_when_a_project_has_too_much() {
        let f = ProjectFixture::new("alice/sites").await;
        let project = f.project().await;
        let (storage, id) = (&project.storage, project.id);
        let mut sites = Vec::new();
        for body in ["live", "old", "preview"] {
            let nar = nar(directory(&[("index.html", file(body.as_bytes()))]));
            sites.push(store(storage, id, &nar).await);
        }
        let [live, old, preview] = &sites[..] else {
            unreachable!()
        };
        let resize = async |site: &str, size: i64| {
            let sql = "UPDATE shelter_site_nars SET size = ? WHERE nar_id = ?";
            execute(&f.state.db, sql, [size.into(), site.into()]).await;
        };
        let trim = async |wanted: &[&str]| {
            let mut tx = storage.write_tx().await.unwrap();
            let removed = storage.trim_sites(&mut tx, id, wanted).await.unwrap();
            tx.commit().await.unwrap();
            removed
        };
        // Two deployments have the bytes of `live`, which count once.
        let wanted = [&**live, old, live, preview];
        resize(live, MAX_PROJECT_SITE_BYTES - 200).await;
        resize(old, 100).await;
        resize(preview, 100).await;
        assert_eq!(trim(&wanted).await, HashSet::new());
        // One byte too many. The small one after it goes, too: it matters less.
        resize(old, 201).await;
        let gone = HashSet::from([old.clone(), preview.clone()]);
        assert_eq!(trim(&wanted).await, gone);
        let served = read(storage, id, live, "/").await;
        assert_eq!(served.as_deref(), Some(&b"live"[..]));
        resize(live, MAX_PROJECT_SITE_BYTES + 1).await;
        assert_eq!(trim(&wanted).await, HashSet::from([live.clone()]));
    }
}
