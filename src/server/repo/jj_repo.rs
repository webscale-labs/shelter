//! The per-project jj repository: a cache on the local disk, in `<data>/jj/<project id>/`.
//!
//! It holds jj's operation store, operation heads, index and submodule store; commits, trees and
//! files come from the project through [`ShelterBackend`]. Deleting the directory loses nothing:
//! the next read rebuilds it.
//!
//! Each Shelter operation that a read asks for is mirrored into one jj operation. Its view holds
//! the bookmarks and tags (`RefTarget` merges), its heads are their added terms and those of the
//! proposal refs (the root commit when there are none; proposal refs are not jj bookmarks, so
//! their commits are visible to revsets without showing up as refs), and its metadata attribute
//! [`OP_SEQ_ATTRIBUTE`] names the Shelter
//! operation. Before each mirrored operation, every commit of the project's commit graph is
//! indexed, so commits that no ref reaches are known to jj as hidden commits whatever reads came
//! before. Operations are mirrored in the order they are asked for, each on top of the last one.
//! `repo/shelter/ops/<seq>` maps a Shelter operation to its jj operation, the number of graph
//! commits then, and the number of commits its index had (to notice jj rebuilding the index).
//!
//! Each operation's index builds on its parent's, so the index of the head operation has every
//! commit any operation of the directory indexed. The cache keeps the head repository in memory
//! and builds every loaded operation around its index ([`RepoLoader::create_from`]): mirroring
//! and loading read no index from disk unless another process moved the head. An operation is
//! mirrored again only when the head's index lacks commits pushed since, so every operation knows
//! every stored commit.
//!
//! An operation that dropped commits (`prune`) leaves the index listing commits the project no
//! longer has. Each [`Project`] instance checks the index against its commit graph before its
//! first read and after each rebuild of its index, and clears the directory if a commit is gone.
//!
//! jj work runs as [jobs](super::job). Mirroring holds the project's mirror lock (moved into the
//! job, so an abandoned request does not release it early) and a file lock, `<project id>.lock`,
//! which also orders it with other processes and with [`delete_cache`]. Repositories already
//! loaded are served without waiting for a running mirror.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use jj_lib::backend::BackendError;
use jj_lib::backend::CommitId;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::config::StackedConfig;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::default_index::DefaultReadonlyIndex;
use jj_lib::default_submodule_store::DefaultSubmoduleStore;
use jj_lib::lock::FileLock;
use jj_lib::merge::Merge;
use jj_lib::object_id::ObjectId as _;
use jj_lib::op_store;
use jj_lib::op_store::OperationId;
use jj_lib::op_store::RefTarget;
use jj_lib::operation::Operation;
use jj_lib::ref_name::RefNameBuf;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::repo::Repo as _;
use jj_lib::repo::RepoLoader;
use jj_lib::repo::StoreFactories;
use jj_lib::settings::UserSettings;
use jj_lib::signing::Signer;
use jj_lib::simple_op_heads_store::SimpleOpHeadsStore;
use jj_lib::simple_op_store::SimpleOpStore;
use jj_lib::transaction::Transaction;
use lru::LruCache;
use parking_lot::Mutex;
use shelter_proto::http::error_code;
use shelter_proto::ids::is_valid_term_count;
use shelter_proto::pb;
use tokio::sync::Semaphore;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Project;
use crate::server::repo::backend::BACKEND_NAME;
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::job;
use crate::server::repo::job::Busy;
use crate::server::repo::job::Cancelled;
use crate::server::repo::job::JobError;
use crate::server::repo::merges::TooComplex;
use crate::server::repo::snapshot::RevsetContext;

/// The operation metadata attribute that names the mirrored Shelter operation.
pub const OP_SEQ_ATTRIBUTE: &str = "shelter.op_seq";

/// The email of jj's settings on the server. It matches no commit, so `mine()` is empty.
pub const USER_EMAIL: &str = "shelter@invalid";

/// Commits indexed in one step, with their signatures prefetched together.
const INDEX_BATCH: usize = 1024;

/// The jj repository of one [`Project`] instance: the directory, the repositories loaded lately,
/// and the limit of the project's jj jobs.
pub struct JjCache {
    dir: PathBuf,
    state: Mutex<State>,
    mirror: Arc<tokio::sync::Mutex<()>>,
    jobs: Arc<Semaphore>,
    /// Memory of the folders that jj read since it last dropped them.
    folders: AtomicU64,
}

/// See [`JjCache::read_folder`].
const KEPT_FOLDERS: u64 = 64 << 20;

struct State {
    /// The project's index generation that the directory was last checked against.
    checked: Option<u64>,
    /// Loaded repositories by Shelter operation.
    repos: LruCache<u64, Arc<JjRepo>>,
    /// The repository at the directory's head operation, as last seen by this instance.
    head: Option<Head>,
}

/// The repository at the directory's head operation and the graph commits its index has (0 when
/// unknown).
#[derive(Clone)]
struct Head {
    repo: Arc<ReadonlyRepo>,
    commits: usize,
}

/// A jj repository at a mirrored Shelter operation.
pub struct JjRepo {
    pub op_seq: u64,
    pub repo: Arc<ReadonlyRepo>,
    /// The default bookmark in storage, which only changes with an operation. That of the loaded
    /// project can be older.
    pub trunk: String,
    /// Revset aliases and the ID prefix index of this operation.
    pub revsets: RevsetContext,
    /// Commits of the project's graph when the operation was mirrored, all of them indexed.
    commits: usize,
}

impl JjCache {
    pub fn new(dir: PathBuf, loaded_ops: usize, jobs: usize) -> Self {
        Self {
            dir,
            state: Mutex::new(State {
                checked: None,
                repos: LruCache::new(NonZeroUsize::new(loaded_ops).unwrap_or(NonZeroUsize::MIN)),
                head: None,
            }),
            mirror: Arc::new(tokio::sync::Mutex::new(())),
            jobs: Arc::new(Semaphore::new(jobs.max(1))),
            folders: AtomicU64::new(0),
        }
    }

    pub fn jobs(&self) -> Arc<Semaphore> {
        self.jobs.clone()
    }

    /// Counts a folder of `bytes` that jj reads and then keeps. Its store limits how many it keeps,
    /// but not how large they are, so they are all dropped once they take [`KEPT_FOLDERS`].
    pub fn read_folder(&self, bytes: u64) {
        if self.folders.fetch_add(bytes, Ordering::Relaxed) + bytes < KEPT_FOLDERS {
            return;
        }
        self.folders.store(0, Ordering::Relaxed);
        let state = self.state.lock();
        let loaded = state.repos.iter().map(|(_, repo)| &repo.repo);
        for repo in loaded.chain(state.head.iter().map(|head| &head.repo)) {
            repo.store().clear_caches();
        }
    }

    /// A loaded repository, if the directory was checked against this index generation and the
    /// repository's index has every commit of the graph (`commits` long).
    fn loaded(&self, generation: u64, commits: usize, seq: u64) -> Option<Arc<JjRepo>> {
        let mut state = self.state.lock();
        if state.checked != Some(generation) {
            return None;
        }
        state
            .repos
            .get(&seq)
            .filter(|repo| repo.commits >= commits)
            .cloned()
    }
}

/// The lock file of a project's jj directory.
fn lock_path(dir: &Path) -> PathBuf {
    dir.with_extension("lock")
}

/// The message of `err` followed by its causes.
pub fn error_chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// An internal error from jj, with its causes.
pub fn jj_err(err: impl std::error::Error) -> ApiError {
    ApiError::internal(format!("jj: {}", error_chain(&err)))
}

/// A backend error: `object_not_found` for a missing object, `too_complex` for a merge that the
/// server doesn't do ([`TooComplex`]), `timeout` for work that had to stop, `merges_busy` for
/// work that found no room ([`Busy`]), internal otherwise.
pub fn backend_err(err: BackendError) -> ApiError {
    if let Some(err) = TooComplex::of(&err) {
        return err.into();
    }
    match &err {
        BackendError::Other(other) if other.is::<Cancelled>() => JobError::TimedOut.into(),
        BackendError::Other(other) if other.is::<Busy>() => Busy::counted().into(),
        BackendError::ObjectNotFound {
            object_type, hash, ..
        } => ApiError::not_found(
            "object_not_found",
            format!("{object_type} {hash} not found"),
        ),
        _ => jj_err(err),
    }
}

/// The jj repository of `project` at Shelter operation `seq`, whose view is `view`. Mirrors the
/// operation first if needed.
pub async fn repo_at(project: &Arc<Project>, seq: u64, view: &pb::View) -> ApiResult<Arc<JjRepo>> {
    let cache = &project.jj;
    let generation = project.index_generation();
    let commits = project.with_graph(|graph| graph.commit_count());
    if let Some(repo) = cache.loaded(generation, commits, seq) {
        return Ok(repo);
    }
    let guard = cache.mirror.clone().lock_owned().await;
    if let Some(repo) = cache.loaded(generation, commits, seq) {
        return Ok(repo);
    }
    let (check, head) = {
        let state = cache.state.lock();
        (state.checked != Some(generation), state.head.clone())
    };
    let mirror = Mirror {
        project: project.clone(),
        dir: cache.dir.clone(),
        seq,
        view: view.clone(),
        check,
        head,
    };
    let owner = project.clone();
    let (repo, commits) = job::run(project, None, move || {
        let _guard = guard;
        let (repo, head) = mirror.run()?;
        let commits = head.commits;
        // Stored before the mirror lock is released, so the next mirror builds on it.
        owner.jj.state.lock().head = Some(head);
        Ok::<_, ApiError>((repo, commits))
    })
    .await?;
    let trunk = project.storage.default_bookmark(project.id).await?;
    let repo = Arc::new(JjRepo {
        op_seq: seq,
        repo,
        revsets: RevsetContext::new(&trunk),
        trunk,
        commits,
    });
    let mut state = cache.state.lock();
    if state.checked != Some(generation) {
        state.repos.clear();
        state.checked = Some(generation);
    }
    state.repos.put(seq, repo.clone());
    Ok(repo)
}

/// Deletes the jj directory of a deleted project. It is moved aside under the file lock, so
/// mirrors in flight finish first (and then find the project gone), and removed after the lock
/// is released.
pub async fn delete_cache(dir: PathBuf) {
    let deleted = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        let Some(root) = dir.parent() else {
            return Ok(());
        };
        if !root.exists() {
            return Ok(());
        }
        let trash = {
            let _lock = FileLock::lock(lock_path(&dir)).map_err(std::io::Error::other)?;
            if !dir.exists() {
                return Ok(());
            }
            trash(&dir, root)?
        };
        std::fs::remove_dir_all(trash)
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|deleted| deleted);
    if let Err(err) = deleted {
        tracing::warn!("deleting a jj cache failed: {err}");
    }
}

/// Moves `dir` aside to a unique `trash-*` path in `parent`, which [`sweep_trash`] removes when
/// the caller does not.
fn trash(dir: &Path, parent: &Path) -> std::io::Result<PathBuf> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let trash = parent.join(format!("trash-{name}-{unique}"));
    std::fs::rename(dir, &trash)?;
    Ok(trash)
}

/// The settings of every jj repository of the server.
pub fn settings() -> ApiResult<UserSettings> {
    let mut config = StackedConfig::with_defaults();
    let layer = ConfigLayer::parse(
        ConfigSource::User,
        &format!(
            r#"
user.name = "Shelter"
user.email = "{USER_EMAIL}"
operation.hostname = "shelter-server"
operation.username = "shelter-server"
"#
        ),
    )
    .map_err(jj_err)?;
    config.add_layer(layer);
    UserSettings::from_config(config).map_err(jj_err)
}

/// Loads (and mirrors if needed) one operation, under the directory's file lock.
struct Mirror {
    project: Arc<Project>,
    dir: PathBuf,
    seq: u64,
    view: pb::View,
    /// Whether to check the index against the project's commit graph first.
    check: bool,
    /// The head repository this instance last saw, reused if it is still the head.
    head: Option<Head>,
}

/// A loaded operation: its repository and the new head.
type Loaded = (Arc<ReadonlyRepo>, Head);

impl Mirror {
    /// Returns the repository and the head repository.
    fn run(self) -> ApiResult<Loaded> {
        let root = self
            .dir
            .parent()
            .expect("the jj directory is in the jj root");
        std::fs::create_dir_all(root).map_err(io_err(root))?;
        let _lock = FileLock::lock(lock_path(&self.dir)).map_err(jj_err)?;
        futures::executor::block_on(async {
            // A delete that took the lock first moved the directory away; don't recreate it.
            if !self.project.storage.project_exists(self.project.id).await? {
                return Err(ApiError::not_found(
                    error_code::PROJECT_NOT_FOUND,
                    format!("project {} was deleted", self.project.key),
                ));
            }
            self.run_locked().await
        })
    }

    fn repo_dir(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn op_file(&self, seq: u64) -> PathBuf {
        self.repo_dir()
            .join("shelter")
            .join("ops")
            .join(seq.to_string())
    }

    async fn run_locked(&self) -> ApiResult<Loaded> {
        let settings = settings()?;
        let commits = self.project.with_graph(|graph| graph.commit_count());
        let opened = async {
            let loader = self.open(&settings).await?;
            self.head(&loader).await
        };
        let head = match opened.await {
            Ok(head) if !self.check || self.index_is_live(&head.repo)? => head,
            Ok(_) => {
                tracing::info!(
                    project = %self.project.key,
                    "the jj cache lists commits the project dropped; rebuilding it"
                );
                self.rebuild(&settings).await?
            }
            // jj writes some files without a sync, so a power loss can leave them empty.
            Err(err) => {
                tracing::warn!(
                    project = %self.project.key,
                    "the jj cache is damaged; rebuilding it: {err}"
                );
                self.rebuild(&settings).await?
            }
        };
        // The head's index has every commit an earlier operation indexed. If it lacks commits
        // pushed since, the operation is mirrored again to index them.
        if let Some(op_id) = self.mirrored_op()?
            && head.commits >= commits
        {
            match head.repo.loader().load_operation(&op_id).await {
                Ok(op) => {
                    if let Some(repo) = with_index(&head.repo, op).await? {
                        return Ok((repo, head));
                    }
                    tracing::warn!(
                        project = %self.project.key,
                        seq = self.seq,
                        "the jj index lacks heads of a mirrored operation, mirroring again"
                    );
                }
                Err(err) => tracing::warn!(
                    project = %self.project.key,
                    seq = self.seq,
                    "mirrored jj operation is unreadable, mirroring again: {err}"
                ),
            }
        }
        let repo = self.mirror(head.repo).await?;
        let mapping = Mapping {
            op_id: repo.op_id().clone(),
            commits,
            index_commits: default_index(&repo)?.num_commits(),
        };
        write_file(&self.op_file(self.seq), mapping.to_string().as_bytes())?;
        let head = Head {
            repo: repo.clone(),
            commits,
        };
        Ok((repo, head))
    }

    /// Starts the directory anew.
    async fn rebuild(&self, settings: &UserSettings) -> ApiResult<Head> {
        self.clear()?;
        let loader = self.open(settings).await?;
        Ok(Head {
            repo: loader.load_at_head().await.map_err(jj_err)?,
            commits: 0,
        })
    }

    /// The repository at the directory's head operation: the one this instance last saw if it
    /// is still the only head, else loaded from disk.
    async fn head(&self, loader: &RepoLoader) -> ApiResult<Head> {
        if let Some(head) = &self.head {
            let op_heads = loader
                .op_heads_store()
                .get_op_heads()
                .await
                .map_err(jj_err)?;
            if op_heads.as_slice() == [head.repo.op_id().clone()] {
                return Ok(head.clone());
            }
        }
        let repo = loader.load_at_head().await.map_err(jj_err)?;
        let commits = self.recorded_commits(&repo)?;
        Ok(Head { repo, commits })
    }

    /// The graph commits the index of `repo`'s operation has, as recorded when it was mirrored;
    /// 0 when unknown, or when the index has fewer commits than then (jj rebuilt it, for example
    /// after an index format change, from the commits operations reference only).
    fn recorded_commits(&self, repo: &ReadonlyRepo) -> ApiResult<usize> {
        let Some(seq) = repo
            .operation()
            .metadata()
            .attributes
            .get(OP_SEQ_ATTRIBUTE)
            .and_then(|seq| seq.parse().ok())
        else {
            return Ok(0);
        };
        let Some(mapping) = read_mapping(&self.op_file(seq))? else {
            return Ok(0);
        };
        let index_commits = default_index(repo)?.num_commits();
        Ok(
            if mapping.op_id == *repo.op_id() && index_commits >= mapping.index_commits {
                mapping.commits
            } else {
                0
            },
        )
    }

    /// Store factories whose backend reads this project.
    fn factories(&self) -> StoreFactories {
        let mut factories = StoreFactories::empty();
        let project = self.project.clone();
        factories.add_backend(
            BACKEND_NAME,
            Box::new(move |_settings, _path| Ok(Box::new(ShelterBackend::new(&project)))),
        );
        factories.add_op_store(
            SimpleOpStore::name(),
            Box::new(|_settings, path, root_data| {
                Ok(Box::new(SimpleOpStore::load(path, root_data)))
            }),
        );
        factories.add_op_heads_store(
            SimpleOpHeadsStore::name(),
            Box::new(|_settings, path| Ok(Box::new(SimpleOpHeadsStore::load(path)))),
        );
        factories.add_index_store(
            DefaultIndexStore::name(),
            Box::new(|_settings, path| Ok(Box::new(DefaultIndexStore::load(path)))),
        );
        factories.add_submodule_store(
            DefaultSubmoduleStore::name(),
            Box::new(|_settings, path| Ok(Box::new(DefaultSubmoduleStore::load(path)))),
        );
        factories
    }

    /// Opens the repository, creating it first if it is missing or was left half created.
    /// Removes what earlier clears and deletes could not.
    async fn open(&self, settings: &UserSettings) -> ApiResult<RepoLoader> {
        sweep_trash(&self.dir);
        if let Some(root) = self.dir.parent() {
            sweep_trash(root);
        }
        let repo_dir = self.repo_dir();
        let ready = repo_dir.join("shelter").join("ready");
        if !ready.exists() {
            if repo_dir.exists() {
                self.clear()?;
            }
            std::fs::create_dir_all(&repo_dir).map_err(io_err(&repo_dir))?;
            let signer = Signer::from_settings(settings).map_err(jj_err)?;
            ReadonlyRepo::init(
                settings,
                &repo_dir,
                &|_settings, _path| Ok(Box::new(ShelterBackend::new(&self.project))),
                signer,
                ReadonlyRepo::default_op_store_initializer(),
                ReadonlyRepo::default_op_heads_store_initializer(),
                ReadonlyRepo::default_index_store_initializer(),
                ReadonlyRepo::default_submodule_store_initializer(),
            )
            .await
            .map_err(jj_err)?;
            write_file(&ready, b"")?;
        }
        RepoLoader::init_from_file_system(settings, &repo_dir, &self.factories()).map_err(jj_err)
    }

    /// Moves the repository aside and deletes it. Repositories loaded from it keep their open
    /// files.
    fn clear(&self) -> ApiResult<()> {
        let repo_dir = self.repo_dir();
        let trash = trash(&repo_dir, &self.dir).map_err(io_err(&repo_dir))?;
        if let Err(err) = std::fs::remove_dir_all(&trash) {
            tracing::warn!(path = %trash.display(), "removing an old jj cache failed: {err}");
        }
        Ok(())
    }

    /// True if every commit of the index is still in the project. Index heads suffice: the
    /// project keeps the ancestors of each commit it keeps.
    fn index_is_live(&self, head: &ReadonlyRepo) -> ApiResult<bool> {
        let heads: Vec<CommitId> = head
            .readonly_index()
            .as_index()
            .all_heads_for_gc()
            .map_err(jj_err)?
            .collect();
        Ok(self
            .project
            .with_graph(|graph| heads.iter().all(|id| graph.contains(id.as_bytes()))))
    }

    /// The jj operation this Shelter operation was mirrored to, if it was.
    fn mirrored_op(&self) -> ApiResult<Option<OperationId>> {
        Ok(read_mapping(&self.op_file(self.seq))?.map(|mapping| mapping.op_id))
    }

    /// Indexes every commit of the project's graph that the index lacks, in batches, parents
    /// first, with the signatures of each batch read together.
    async fn index_graph(&self, tx: &mut Transaction) -> ApiResult<()> {
        let candidates: Vec<Bytes> = self
            .project
            .with_graph(|graph| graph.commits().skip(1).map(|(id, _)| id.clone()).collect());
        let index = tx.base_repo().readonly_index().as_index();
        let mut pending = Vec::new();
        for id in candidates {
            if !index.has_id(&CommitId::from_bytes(&id)).map_err(jj_err)? {
                pending.push(id);
            }
        }
        let store = tx.base_repo().store().clone();
        let job = job::current();
        for batch in pending.chunks(INDEX_BATCH) {
            job::check()?;
            job::prefetch_signatures(&self.project, batch).await?;
            let mut commits = Vec::with_capacity(batch.len());
            for id in batch {
                let id = CommitId::from_bytes(id);
                commits.push(store.get_commit_async(&id).await.map_err(backend_err)?);
            }
            tx.repo_mut()
                .index_commits(&commits)
                .await
                .map_err(backend_err)?;
            if let Some(job) = &job {
                job.clear_signatures();
            }
        }
        Ok(())
    }

    /// Writes the jj operation of this Shelter operation on top of `base`.
    async fn mirror(&self, base: Arc<ReadonlyRepo>) -> ApiResult<Arc<ReadonlyRepo>> {
        let store = base.store().clone();
        let bookmarks = ref_targets(&self.view.bookmarks);
        let tags = ref_targets(&self.view.tags);
        let proposals = ref_targets(&self.view.proposals);
        let targets = || {
            bookmarks
                .values()
                .chain(tags.values())
                .chain(proposals.values())
        };
        // Every term must be in the project: a prune may have dropped an older view's commits.
        let terms: Vec<&CommitId> = targets()
            .flat_map(|target| target.as_merge().iter().flatten())
            .collect();
        let missing = self
            .project
            .with_graph(|graph| terms.iter().any(|id| !graph.contains(id.as_bytes())));
        if missing {
            return Err(ApiError::not_found(
                "operation_not_found",
                format!(
                    "operation {} of project {} refers to commits the project no longer has",
                    self.seq, self.project.key
                ),
            ));
        }
        let mut head_ids: HashSet<CommitId> = targets()
            .flat_map(|target| target.added_ids().cloned())
            .collect();
        if head_ids.is_empty() {
            head_ids.insert(store.root_commit_id().clone());
        }

        let mut tx = base.start_transaction();
        self.index_graph(&mut tx).await?;
        let mut view = op_store::View::make_root(store.root_commit_id().clone());
        view.head_ids = head_ids;
        view.local_bookmarks = bookmarks;
        view.local_tags = tags;
        tx.repo_mut().set_view(view);
        tx.set_attribute(OP_SEQ_ATTRIBUTE.to_owned(), self.seq.to_string());
        tx.commit(format!("mirror Shelter operation {}", self.seq))
            .await
            .map_err(jj_err)
    }
}

/// An operation mapping file: `<jj operation id> <graph commits> <index commits>`.
struct Mapping {
    op_id: OperationId,
    /// Commits of the project's graph when the operation was mirrored.
    commits: usize,
    /// Commits of the operation's index (jj's count, with the root).
    index_commits: u32,
}

impl std::fmt::Display for Mapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} {}",
            self.op_id.hex(),
            self.commits,
            self.index_commits
        )
    }
}

/// Reads an operation mapping file, if it exists.
fn read_mapping(file: &Path) -> ApiResult<Option<Mapping>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(io_err(file)(err)),
    };
    let mut fields = text.split_whitespace();
    let (Some(op_id), Some(commits), Some(index_commits)) = (
        fields.next().and_then(OperationId::try_from_hex),
        fields.next().and_then(|commits| commits.parse().ok()),
        fields.next().and_then(|count| count.parse().ok()),
    ) else {
        return Ok(None);
    };
    Ok(Some(Mapping {
        op_id,
        commits,
        index_commits,
    }))
}

/// The default index of `repo`, the only index store the cache uses.
fn default_index(repo: &ReadonlyRepo) -> ApiResult<&DefaultReadonlyIndex> {
    repo.readonly_index()
        .downcast_ref::<DefaultReadonlyIndex>()
        .ok_or_else(|| ApiError::internal("the jj index is not the default index"))
}

/// The repository at `op`, built around the index of `head` (whose operation descends from
/// `op`, so its index has every commit `op`'s has) instead of loading `op`'s index from disk.
/// Repositories built this way share the index's segments. `None` if the index lacks a head of
/// `op`'s view, which jj would otherwise panic on.
async fn with_index(
    head: &Arc<ReadonlyRepo>,
    op: Operation,
) -> ApiResult<Option<Arc<ReadonlyRepo>>> {
    if op.id() == head.op_id() {
        return Ok(Some(head.clone()));
    }
    let view = op.view().await.map_err(jj_err)?;
    let index = head.readonly_index().as_index();
    for id in view.heads() {
        if !index.has_id(id).map_err(jj_err)? {
            return Ok(None);
        }
    }
    let index = default_index(head)?.clone();
    Ok(Some(head.loader().create_from(op, view, Box::new(index))))
}

/// Removes the `trash-*` entries of `dir` that earlier clears and deletes left behind.
fn sweep_trash(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with("trash-")
            && let Err(err) = std::fs::remove_dir_all(entry.path())
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %entry.path().display(), "removing an old jj cache failed: {err}");
        }
    }
}

/// jj's targets of the refs of a Shelter view; empty terms are absent.
fn ref_targets(refs: &[pb::Ref]) -> BTreeMap<RefNameBuf, RefTarget> {
    refs.iter()
        .filter_map(|named| {
            let terms: Vec<Option<CommitId>> = named
                .target
                .as_ref()?
                .terms
                .iter()
                .map(|id| (!id.is_empty()).then(|| CommitId::from_bytes(id)))
                .collect();
            if !is_valid_term_count(terms.len()) {
                return None;
            }
            let target = RefTarget::from_merge(Merge::from_vec(terms));
            Some((RefNameBuf::from(named.name.clone()), target))
        })
        .collect()
}

fn io_err(path: &Path) -> impl FnOnce(std::io::Error) -> ApiError + '_ {
    move |err| ApiError::internal(format!("{}: {err}", path.display()))
}

/// Writes a file atomically.
fn write_file(path: &Path, contents: &[u8]) -> ApiResult<()> {
    let dir = path.parent().expect("a file in a directory");
    std::fs::create_dir_all(dir).map_err(io_err(dir))?;
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, contents).map_err(io_err(&temp))?;
    std::fs::rename(&temp, path).map_err(io_err(path))
}
