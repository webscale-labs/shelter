//! The files that a project has beside the database, under the data directory.
//!
//! Every kind has one directory with a subdirectory per project, named by the project's ID, so
//! that deleting a project can delete them all ([`remove`]) and the server can find those of
//! projects that are gone ([`sweep`]).

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use sea_orm::{EntityTrait as _, QuerySelect as _};

use crate::AppState;
use crate::server::ci;
use crate::server::ci_options;
use crate::server::entities::project;
use crate::server::repo::jj_repo;
use crate::server::typeid::ProjectId;

/// What a directory of the data directory holds for each project.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectFiles {
    /// Memory snapshots of virtual machines whose build failed, by job.
    DebugSnapshots,
    /// Both NARs of outputs that did not rebuild bit for bit.
    ReproNars,
    /// The state files of Hercules CI effects.
    EffectState,
    /// The closures that effects run.
    EffectClosures,
    /// Code intelligence indices, by commit.
    ScipIndices,
    /// What remote runners uploaded for jobs that still run, by job.
    RunnerUploads,
    /// The key that signs the project's Nix binary cache.
    CacheKey,
    /// The disks with the data of its apps ([`app_data`](crate::server::app_data)).
    AppData,
}

impl ProjectFiles {
    const ALL: [Self; 8] = [
        Self::DebugSnapshots,
        Self::ReproNars,
        Self::EffectState,
        Self::EffectClosures,
        Self::ScipIndices,
        Self::RunnerUploads,
        Self::CacheKey,
        Self::AppData,
    ];

    pub(crate) fn root(self, data_dir: &Path) -> PathBuf {
        data_dir.join(match self {
            Self::DebugSnapshots => "debug-snapshots",
            Self::ReproNars => "repro-nars",
            Self::EffectState => "effect-state",
            Self::EffectClosures => "effect-closures",
            Self::ScipIndices => "scip-indices",
            Self::RunnerUploads => "runner-uploads",
            Self::CacheKey => "nix-cache-keys",
            Self::AppData => "app-data",
        })
    }

    /// The directory of `project`, which may not exist yet.
    pub(crate) fn dir(self, data_dir: &Path, project: &ProjectId) -> PathBuf {
        self.root(data_dir).join(project.as_str())
    }
}

/// The directories in `data_dir` with a subdirectory per project.
pub(crate) fn roots(data_dir: &Path) -> impl Iterator<Item = PathBuf> {
    ProjectFiles::ALL
        .into_iter()
        .map(|kind| kind.root(data_dir))
}

/// Deletes the files of `project`, also the sources that CI fetched with its credentials, trying
/// every kind before it reports the first failure. Blocks.
///
/// Its build cache may be in use by a job, so the runner deletes that between two
/// ([`ci::collect_caches`](crate::server::ci::collect_caches)).
pub(crate) fn remove(data_dir: &Path, project: &ProjectId) -> anyhow::Result<()> {
    let runner = ci_options::state_dir(data_dir);
    let mut result = ci::guest::evict_source_bundles(&runner, project.as_str());
    for kind in ProjectFiles::ALL {
        let dir = kind.dir(data_dir, project);
        let removed =
            remove_dir(&dir).with_context(|| format!("could not delete {}", dir.display()));
        result = result.and(removed);
    }
    result
}

/// Deletes the files that no project owns: those of projects deleted while a job still wrote
/// them, or by a server that stopped or could not delete them. The data of apps has a sweep of its own
/// ([`app_data::sweep`](crate::server::app_data::sweep)), as people can't make it again.
pub(crate) async fn sweep(state: &AppState) -> anyhow::Result<()> {
    for dir in state.registry.storage().ownerless_jj_dirs().await? {
        tracing::info!(path = %dir.display(), "deleting the jj cache of a deleted project");
        jj_repo::delete_cache(dir).await;
    }
    let data_dir = state.data_dir.clone();
    let found = tokio::task::spawn_blocking(move || list(&data_dir)).await??;
    if found.is_empty() {
        return Ok(());
    }
    // After the listing: a project has its row before its first file.
    let owned: HashSet<String> = project::Entity::find()
        .select_only()
        .column(project::Column::Id)
        .into_tuple::<String>()
        .all(&state.db)
        .await?
        .into_iter()
        .collect();
    tokio::task::spawn_blocking(move || {
        for (name, path) in found {
            if !owned.contains(&name) {
                tracing::info!(path = %path.display(), "deleting the files of a deleted project");
                if let Err(error) = remove_dir(&path) {
                    tracing::warn!(path = %path.display(), %error, "could not delete the files of a deleted project");
                }
            }
        }
    })
    .await?;
    Ok(())
}

/// Every entry of the directories of [`ProjectFiles`] but the data of apps, by its name.
fn list(data_dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let mut found = Vec::new();
    let kinds = ProjectFiles::ALL.into_iter();
    for kind in kinds.filter(|kind| *kind != ProjectFiles::AppData) {
        let root = kind.root(data_dir);
        let entries = match std::fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("could not list {}", root.display()));
            }
        };
        for entry in entries {
            let entry = entry?;
            found.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        }
    }
    Ok(found)
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => std::fs::remove_file(path),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::proposals::rows;
    use crate::server::storage::ProjectPath;
    use crate::tests::create_project;
    use crate::tests::fixture::ProjectFixture;

    fn fill(state: &AppState, project: &ProjectId) -> Vec<PathBuf> {
        ProjectFiles::ALL
            .iter()
            .map(|kind| {
                let dir = kind.dir(&state.data_dir, project);
                std::fs::create_dir_all(dir.join("a/b")).unwrap();
                std::fs::write(dir.join("a/b/secret"), "x").unwrap();
                dir
            })
            .collect()
    }

    #[tokio::test]
    async fn the_files_of_a_project_go_with_it_and_a_sweep_removes_what_is_left() {
        let f = ProjectFixture::new("alice/gone").await;
        let state = f.state.clone();
        create_project(&f.app, "alice/kept").await;
        crate::server::subprojects::create(&state, &f.project().await, "wiki")
            .await
            .unwrap();
        let mut projects = Vec::new();
        for path in ["alice/gone", "alice/gone+wiki", "alice/kept"] {
            let path = ProjectPath::parse(path).unwrap();
            let id = rows::project_id(&state.registry.get(&path).await.unwrap());
            projects.push((id.clone(), fill(&state, &id)));
        }
        let kept = projects.pop().unwrap();
        let bundles = ci_options::state_dir(&state.data_dir).join("dependency-bundles");
        std::fs::create_dir_all(&bundles).unwrap();
        let bundle = |project: &ProjectId| {
            // As `playpen_nix` names them.
            bundles.join(format!(
                "private-{}-{}-{}.tar",
                project.as_str(),
                "a".repeat(64),
                "b".repeat(64)
            ))
        };
        for project in [&projects[0].0, &kept.0] {
            std::fs::write(bundle(project), "x").unwrap();
        }
        f.delete().await;
        assert!(!bundle(&projects[0].0).exists());
        assert!(bundle(&kept.0).exists());
        for (_, dirs) in &projects {
            assert!(dirs.iter().all(|dir| !dir.exists()), "{dirs:?}");
        }
        assert!(kept.1.iter().all(|dir| dir.join("a/b/secret").exists()));

        // A job that still ran wrote more, and the server stopped before it deleted the jj cache.
        let late = fill(&state, &projects[0].0);
        let jj = |id: &ProjectId| {
            let dir = state.registry.storage().jj_dir(id.storage_id());
            std::fs::create_dir_all(dir.join("repo")).unwrap();
            dir
        };
        let (late_jj, kept_jj) = (jj(&projects[0].0), jj(&kept.0));
        sweep(&state).await.unwrap();
        // The data of apps stays for a while, in case the database is an older one.
        let data = ProjectFiles::AppData.root(&state.data_dir);
        for dir in &late {
            assert_eq!(dir.exists(), dir.starts_with(&data), "{dir:?}");
        }
        assert!(!late_jj.exists() && kept_jj.exists());
        assert!(kept.1.iter().all(|dir| dir.join("a/b/secret").exists()));
    }
}
