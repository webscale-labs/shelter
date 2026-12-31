//! The projects that this server process has loaded, and their creation, edits, moves and deletion.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use shelter_proto::byte_lru::ByteLru;
use shelter_proto::http::error_code;
use shelter_proto::pb;
use tracing::Instrument as _;

use crate::server::background::Background;
use crate::server::error::{ApiError, ApiResult};
use crate::server::permits::Keyed;
use crate::server::project::{
    CacheShares, Caches, Limits, Project, project_info, validate_default_bookmark,
    validate_description,
};
use crate::server::repo::jj_repo;
use crate::server::storage::{Listing, ProjectId, ProjectPath, Storage, now_millis};

/// All projects known to this server process.
pub struct Registry {
    storage: Arc<Storage>,
    limits: Arc<Limits>,
    caches: Arc<Caches>,
    /// The loaded projects. Whoever creates, edits, moves or deletes a project holds the lock until its
    /// rows are written, so nothing slow may run under it, such as a load.
    projects: Arc<tokio::sync::Mutex<Loaded>>,
    /// The turns to load a project ([`Registry::get`]).
    loads: Keyed<ProjectPath>,
}

pub(super) type Loaded = HashMap<ProjectPath, Arc<Project>>;

/// Checks the `project_id` guard of a request for the project `id` at `key`: it must be
/// well-formed and name that project, if it is set.
pub fn check_guard(
    key: &ProjectPath,
    id: ProjectId,
    guard: ApiResult<Option<ProjectId>>,
) -> ApiResult<()> {
    if guard?.is_none_or(|guard| guard == id) {
        return Ok(());
    }
    Err(ApiError::conflict(
        error_code::PROJECT_ID_MISMATCH,
        format!("project {key} has another project_id"),
    ))
}

impl Registry {
    pub fn new(storage: Arc<Storage>, mut limits: Limits) -> Self {
        // A pack that the cache doesn't take would be read whole for each of its objects.
        let largest = ByteLru::<()>::largest(CacheShares::of(limits.cache_bytes).packs) as u64;
        limits.whole_pack_cache_limit = limits.whole_pack_cache_limit.min(largest);
        let projects = Arc::default();
        Self {
            storage,
            caches: Arc::new(Caches::new(&limits, &projects)),
            limits: Arc::new(limits),
            projects,
            loads: Keyed::new(1),
        }
    }

    /// The caches and limits shared by every project of the process.
    pub(crate) fn caches(&self) -> &Caches {
        &self.caches
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    #[cfg(test)]
    pub fn shared_storage(&self) -> Arc<Storage> {
        self.storage.clone()
    }

    /// The project at `key`. A loaded one that storage has replaced by another project is dropped:
    /// another server process deleted or moved it, and created the project that has the path now.
    ///
    /// Only those who want the same project wait for its load, which goes on if they leave.
    pub async fn get(&self, key: &ProjectPath) -> ApiResult<Arc<Project>> {
        let (id, _) = self.stored(key, Ok(None)).await?;
        if let Some(project) = self.loaded_at(key, id).await {
            return Ok(project);
        }
        let turn = self.loads.of(key.clone()).acquire_owned().await;
        let turn = turn.map_err(ApiError::internal)?;
        if let Some(project) = self.loaded_at(key, id).await {
            return Ok(project);
        }
        let (projects, storage) = (self.projects.clone(), self.storage.clone());
        let (limits, caches) = (self.limits.clone(), self.caches.clone());
        let key = key.clone();
        let load = async move {
            let _turn = turn;
            loop {
                let project =
                    Project::load(storage.clone(), key.clone(), limits.clone(), caches.clone());
                let Some(project) = project.await? else {
                    return Err(ApiError::project_not_found(&key));
                };
                let mut projects = projects.lock().await;
                // It may have been edited, moved or deleted since, which took what is loaded off the
                // list.
                if storage.project(&key).await?.as_ref() != Some(&project.config) {
                    continue;
                }
                let project = Arc::new(project);
                projects.insert(key, project.clone());
                return Ok(project);
            }
        };
        let loaded = tokio::spawn(load.in_current_span()).await;
        loaded.map_err(ApiError::internal)?
    }

    /// The project at `key`, if it is loaded and still has the ID `id`.
    async fn loaded_at(&self, key: &ProjectPath, id: ProjectId) -> Option<Arc<Project>> {
        let projects = self.projects.lock().await;
        let project = projects.get(key).filter(|project| project.id == id)?;
        project.touch();
        Some(project.clone())
    }

    /// Creates an ordinary project, with the row that `mirror` writes ([`Registry::store_new`]).
    /// A subproject path is refused with `bad_project_path`.
    pub async fn create(
        &self,
        key: &ProjectPath,
        request: pb::CreateProjectRequest,
        mirror: impl AsyncFnOnce(&Project) -> ApiResult<()>,
        undo: impl AsyncFnOnce(&[(ProjectId, ProjectPath)]),
    ) -> ApiResult<Arc<Project>> {
        if let Some(parent) = key.parent() {
            return Err(ApiError::bad_request(
                "bad_project_path",
                format!("{key} is a subproject path of {parent}; no project can be created there"),
            ));
        }
        let projects = self.projects.lock().await;
        self.store_new(projects, key, request, mirror, undo).await
    }

    /// Creates the empty subproject `slug` of `parent`, in the parent's object format, with the
    /// row that `mirror` writes ([`Registry::store_new`]). Fails with `project_not_found` or
    /// `project_id_mismatch` if `parent` was moved or deleted since the caller loaded it.
    pub async fn create_subproject(
        &self,
        parent: &Project,
        slug: &str,
        mirror: impl AsyncFnOnce(&Project) -> ApiResult<()>,
        undo: impl AsyncFnOnce(&[(ProjectId, ProjectPath)]),
    ) -> ApiResult<Arc<Project>> {
        let key = parent.key.subproject(slug).ok_or_else(|| {
            ApiError::bad_request(
                "bad_project_path",
                format!("{} can't have a subproject {slug:?}", parent.key),
            )
        })?;
        let projects = self.projects.lock().await;
        self.stored(&parent.key, Ok(Some(parent.id))).await?;
        let request = pb::CreateProjectRequest {
            object_format: parent.config.object_format.clone(),
            ..Default::default()
        };
        self.store_new(projects, &key, request, mirror, undo).await
    }

    /// Stores a new project at `key`, and has `mirror` write its live row. Like
    /// [`Registry::update`], the registry stays locked until then, so neither the project nor its
    /// parent can go in between. If `mirror` fails, the project is deleted again, so that the
    /// caller can try once more, and `undo` removes what there is of its row.
    async fn store_new(
        &self,
        mut projects: tokio::sync::MutexGuard<'_, Loaded>,
        key: &ProjectPath,
        request: pb::CreateProjectRequest,
        mirror: impl AsyncFnOnce(&Project) -> ApiResult<()>,
        undo: impl AsyncFnOnce(&[(ProjectId, ProjectPath)]),
    ) -> ApiResult<Arc<Project>> {
        let project = Project::create(
            self.storage.clone(),
            key.clone(),
            request,
            self.limits.clone(),
            self.caches.clone(),
        )
        .await?;
        if let Err(err) = mirror(&project).await {
            match self.storage.delete_project(project.id).await {
                Ok(deleted) => self.forget(projects, &deleted, undo).await,
                Err(kept) => {
                    tracing::error!(project = %key, "a project without a row stays: {}", kept.message);
                }
            }
            return Err(err);
        }
        let project = Arc::new(project);
        projects.insert(key.clone(), project.clone());
        Ok(project)
    }

    /// Edits the project at `key` and moves it to `request.path`, if set, and returns its new
    /// info. `guard` is the parsed `project_id` guard; its error, and a mismatch, count only
    /// once the project is known to exist (§5.13.1). Unset fields keep their value; a request
    /// without any change writes nothing. A change is recorded as an operation: `move project
    /// from {key}` for a move (with or without edits), `edit project` otherwise. The subprojects
    /// of a moved project move along, or nothing moves. Neither a move of a subproject by itself
    /// nor a move to a subproject path is allowed (`bad_project_path`).
    ///
    /// The registry stays locked until `mirror` has written the live rows (with the info and the
    /// operation's timestamp of the project, then of each subproject that moved along), so edits,
    /// moves, deletes and creates of this process apply in one order. The in-memory state of
    /// these projects is evicted; requests in flight keep using it, which stays correct because
    /// storage is keyed by `project_id`, and a push through it after a move fails (see
    /// [`Project::refresh_locked`]).
    ///
    /// If the process stops between the storage write and `mirror`, the rows of all of them keep
    /// the old paths and fields; `projects::reconcile` brings them up to date at the next start.
    pub async fn update(
        &self,
        key: &ProjectPath,
        guard: ApiResult<Option<ProjectId>>,
        request: pb::UpdateProjectRequest,
        mirror: impl AsyncFnOnce(&[(pb::ProjectInfo, i64)]),
    ) -> ApiResult<pb::ProjectInfo> {
        let mut projects = self.projects.lock().await;
        // The stored configuration, not the loaded one: another process may have edited it.
        let (id, mut config) = self.stored(key, guard).await?;
        let target = match &request.path {
            Some(path) => ProjectPath::parse(path).ok_or_else(|| {
                ApiError::bad_request("bad_project_path", format!("invalid project path {path:?}"))
            })?,
            None => key.clone(),
        };
        let moved = target != *key;
        if moved {
            let refusal = if let Some(parent) = key.parent() {
                Some(format!(
                    "{key} is a subproject of {parent} and can't be moved by itself"
                ))
            } else {
                target.parent().map(|parent| {
                    format!("{key} can't be moved to {target}, a subproject path of {parent}")
                })
            };
            if let Some(message) = refusal {
                return Err(ApiError::bad_request("bad_project_path", message));
            }
        }
        let mut edited = false;
        if let Some(bookmark) = request.default_bookmark {
            let bookmark = validate_default_bookmark(bookmark)?;
            edited |= bookmark != config.default_bookmark;
            config.default_bookmark = bookmark;
        }
        if let Some(description) = request.description {
            validate_description(&description)?;
            edited |= description != config.description;
            config.description = description;
        }
        if !moved && !edited {
            let op_seq = self.storage.latest_seq(id).await?.unwrap_or_default();
            return Ok(project_info(key, &config, op_seq));
        }
        let updated = self.storage.update_project(id, &target, &config).await?;
        for project in &updated {
            let (from, to, op) = (&project.from, &project.path, project.op.seq);
            projects.remove(from);
            projects.remove(to);
            if moved {
                tracing::info!(project = %from, %to, op, "moved project");
            } else {
                tracing::info!(project = %from, op, "updated project");
            }
        }
        let mut infos: Vec<_> = updated
            .iter()
            .map(|project| {
                let info = project_info(&project.path, &project.config, project.op.seq);
                (info, project.op.timestamp_millis)
            })
            .collect();
        mirror(&infos).await;
        Ok(infos.swap_remove(0).0)
    }

    /// Deletes the project `id` and its subprojects, with their operations, packs and clone
    /// snapshots, if its scheduled permanent deletion is due at `now`, and returns the IDs and
    /// paths of what it deleted. The schedule is claimed in the same transaction, so a concurrent
    /// cancel keeps the project when it wins and changes nothing when it loses. Like
    /// [`Registry::update`], the registry stays locked until `mirror` has removed the live rows of
    /// the deleted projects, whose IDs and paths it gets. If the process stops before that,
    /// `projects::reconcile` removes them at the next start.
    ///
    /// Requests in flight on a deleted project keep their [`Project`]: their writes fail with
    /// `project_not_found` (foreign keys), and so do their reads of a released pack.
    pub async fn delete_due(
        &self,
        id: ProjectId,
        now: i64,
        mirror: impl AsyncFnOnce(&[(ProjectId, ProjectPath)]),
    ) -> ApiResult<Vec<(ProjectId, ProjectPath)>> {
        // Hold the registry across the delete, so a request that
        // loads the project cannot slip a stale copy in after it is gone.
        let projects = self.projects.lock().await;
        let deleted = self.storage.delete_due(id, now).await?;
        if !deleted.is_empty() {
            self.forget(projects, &deleted, mirror).await;
        }
        Ok(deleted)
    }

    /// Clears what the process and the local disk keep of the projects that storage just
    /// `deleted`: their entries in `projects`, their live rows (with `mirror`), and their jj
    /// caches.
    async fn forget(
        &self,
        mut projects: tokio::sync::MutexGuard<'_, Loaded>,
        deleted: &[(ProjectId, ProjectPath)],
        mirror: impl AsyncFnOnce(&[(ProjectId, ProjectPath)]),
    ) {
        projects.retain(|path, project| {
            deleted
                .iter()
                .all(|(id, gone)| project.id != *id && path != gone)
        });
        for (_, path) in deleted {
            tracing::info!(project = %path, "deleted project");
        }
        mirror(deleted).await;
        drop(projects);
        // After the registry is unlocked: the jj cache is derived data, and in-flight reads of
        // the project may still hold its lock.
        for (id, _) in deleted {
            jj_repo::delete_cache(self.storage.jj_dir(*id)).await;
        }
    }

    /// The ID and stored configuration of the project at `key`, which must exist, then have a
    /// well-formed `guard` naming it, if set.
    async fn stored(
        &self,
        key: &ProjectPath,
        guard: ApiResult<Option<ProjectId>>,
    ) -> ApiResult<(ProjectId, pb::ProjectConfig)> {
        let config = self
            .storage
            .project(key)
            .await?
            .ok_or_else(|| ApiError::project_not_found(key))?;
        let id = ProjectId::from_bytes(&config.project_id)
            .ok_or_else(|| ApiError::internal(format!("project {key} has a bad project_id")))?;
        check_guard(key, id, guard)?;
        Ok((id, config))
    }

    /// Every minute: unloads projects that haven't been used for
    /// `idle`, so memory tracks the set of *active* projects (unloading
    /// is cheap: a project is reloaded from storage on its next request),
    /// and releases the packs and clone snapshots whose grace period ended
    /// (see [`Storage::release_expired`]).
    pub fn spawn_janitor(self: &Arc<Self>, background: &Background, idle: Duration) {
        let registry = self.clone();
        background.every(Duration::from_secs(60), move || {
            let registry = registry.clone();
            async move { registry.clean(idle).await }
        });
    }

    /// One pass of [`Registry::spawn_janitor`].
    pub(crate) async fn clean(&self, idle: Duration) {
        self.projects.lock().await.retain(|key, project| {
            let keep =
                Arc::strong_count(project) > 1 || project.idle_millis() < idle.as_millis() as i64;
            if !keep {
                tracing::info!(project = %key, "unloading idle project");
            }
            keep
        });
        match self.storage.release_expired(now_millis()).await {
            Ok(released) if released != Default::default() => tracing::info!(
                packs = released.packs,
                clones = released.clones,
                "released expired packs and clone snapshots"
            ),
            Ok(_) => {}
            Err(err) => tracing::warn!("releasing expired packs failed: {err}"),
        }
    }

    /// Lists up to `limit` of the projects that `listing` selects, whose path starts with
    /// `prefix`, after `after` (see [`Storage::list_projects`] for the order). Returns
    /// the page and the cursor of the next one ("" when done). Listing never
    /// loads a project.
    pub async fn list(
        &self,
        listing: Listing,
        prefix: &str,
        after: &str,
        limit: usize,
    ) -> ApiResult<(Vec<pb::ProjectInfo>, String)> {
        let mut projects = self
            .storage
            .list_projects(listing, prefix, after, limit + 1)
            .await?;
        let next_after = if projects.len() > limit {
            projects.truncate(limit);
            projects
                .last()
                .map(|(path, ..)| path.to_string())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let infos = projects
            .iter()
            .map(|(path, config, op_seq)| project_info(path, config, *op_seq))
            .collect();
        Ok((infos, next_after))
    }

    /// The project `id`, if it is loaded.
    pub(crate) async fn loaded(&self, id: ProjectId) -> Option<Arc<Project>> {
        let projects = self.projects.lock().await;
        projects.values().find(|project| project.id == id).cloned()
    }

    pub async fn loaded_count(&self) -> usize {
        self.projects.lock().await.len()
    }
}
