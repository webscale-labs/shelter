//! In-memory state of a hosted project, backed by [`Storage`].
//!
//! A project is a set of packs plus a log of operations; the latest
//! operation lists the live packs. Every live object is indexed in memory
//! (`(kind, id)` → pack location) and every commit is kept decoded in a
//! [`CommitGraph`]. Pushes only add packs, so the index grows incrementally;
//! an operation that drops packs (compaction, `shelter-server prune`) makes
//! the project rebuild its index and graph from the new pack list.
//! Readers never observe objects that are not durably published.
//!
//! Read paths never compress: every object has a self-contained full frame
//! (one ranged read, at most one decompression), and fetches forward stored
//! frames verbatim. All compression happens once, when a pack is ingested.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use bytes::Bytes;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream::BoxStream;
use jj_lib::backend::CommitId;
use lru::LruCache;
use parking_lot::Mutex;
use parking_lot::RwLock;
use prost::Message as _;
use shelter_proto::ObjectKind;
use shelter_proto::http::MAX_PUSH_PACKS;
use shelter_proto::http::error_code;
use shelter_proto::ids::is_lower_hex;
use shelter_proto::ids::short_hex;
use shelter_proto::pack::Encoding;
use shelter_proto::pack::ZstdHead;
use shelter_proto::pack::ZstdPieces;
use shelter_proto::pack::max_frame_header_len;
use shelter_proto::pack::parse_frame_header;
use shelter_proto::pack::parse_single_frame;
use shelter_proto::pb;
use shelter_proto::walk::ObjectSource;
use shelter_proto::walk::WalkError;
use tokio::sync::OwnedSemaphorePermit;
use tracing::Instrument as _;
use treat::axum::http::StatusCode;

use crate::server::background::Background;
use crate::server::cache::ByteLru;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::fetch::CloneBuilds;
use crate::server::graph::CommitGraph;
use crate::server::pack_file;
use crate::server::pack_file::IndexHead;
use crate::server::pack_file::IndexPart;
use crate::server::pack_file::PackBuilder;
use crate::server::pack_file::StoredIndex;
use crate::server::push::Checks;
use crate::server::repo::jj_repo;
use crate::server::repo::jj_repo::JjCache;
use crate::server::repo::job;
use crate::server::repo::job::LargeMerges;
use crate::server::repo::job::ScratchBudget;
use crate::server::repo::merges::TooComplex;
use crate::server::storage::Listing;
use crate::server::storage::ProjectId;
use crate::server::storage::ProjectPath;
use crate::server::storage::Storage;
use crate::server::storage::now_millis;
use crate::server::storage::unknown_pack;
use crate::server::visitors::ProjectReads;
use crate::server::work::{STARTED, Work};

/// Server-wide limits and tuning knobs.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Largest accepted pack upload, in bytes.
    pub max_pack_size: u64,
    /// Largest pack accepted inline in a push request, in bytes.
    pub max_inline_pack_size: u64,
    /// Largest accepted decoded object, in bytes.
    pub max_object_size: u64,
    /// zstd level for the full frames the server writes when ingesting
    /// objects that were uploaded as deltas.
    pub compression_level: i32,
    /// Bytes of decoded payloads kept as delta bases while one pack is ingested.
    pub ingest_cache_bytes: usize,
    /// Packs up to this size are cached whole instead of range-read.
    pub whole_pack_cache_limit: u64,
    /// Total memory budget of the caches shared by all projects.
    pub cache_bytes: usize,
    /// Merge small packs once a project has more than this many. Every
    /// push adds a pack; compaction keeps cold-start reads and per-pack
    /// overhead bounded without any manual maintenance.
    pub compact_min_packs: usize,
    /// Packs at least this large are never merged.
    pub compact_max_pack_size: u64,
    /// Upper bound on the size of a merged pack.
    pub compact_max_total: u64,
    /// Full-clone responses up to this size are cached in storage, so
    /// repeated clones cost a file copy (0 disables the cache).
    pub clone_cache_max: u64,
    /// Bytes of objects that jj writes while it merges or rebases (see
    /// `crate::server::repo::job`), for all jobs of the process together. They are never
    /// published, and each job's objects are freed when it ends.
    pub jj_scratch_bytes: usize,
    /// jj repositories kept loaded per project, one per operation.
    pub jj_loaded_ops: usize,
    /// jj jobs (blocking threads) running at once in the process.
    pub jj_jobs: usize,
    /// jj jobs running at once for one project.
    pub jj_project_jobs: usize,
    /// Pages of visitors without an account that render at once: half of the renders that Treat runs
    /// at once, so the pages of users never wait for all of them.
    pub visitor_renders: usize,
    /// Pages to sign in that render at once. They are apart, so that crawlers don't keep users out.
    pub visitor_sign_ins: usize,
    /// Reads for the pages and the REST requests of visitors that run at once in the process. With
    /// one job each, they leave half of `jj_jobs` to users.
    pub visitor_reads: usize,
    /// Those of one project and its subprojects. They leave the rest of `jj_project_jobs` to users.
    pub visitor_project_reads: usize,
    /// Bytes of all pages, and answers of calls, together that wait for visitors to read them. The
    /// small ones ([`visitors::PIECE`](crate::server::visitors::PIECE)) don't count.
    pub visitor_page_bytes: usize,
    /// Protocol, Git, and REST requests of visitors that run at once in the process, each until its
    /// response is sent.
    pub visitor_transfers: usize,
    /// How long such a response waits for a client that takes nothing of it. A slow one takes some.
    pub visitor_idle: std::time::Duration,
    /// Bytes of all bodies of visitors' requests together.
    pub visitor_body_bytes: usize,
    /// How long the body of a visitor's request may take to arrive.
    pub visitor_body_time: std::time::Duration,
    /// Terms of one merge of trees that jj does for the server (`crate::server::repo::merges`).
    pub max_merge_terms: usize,
    /// Commits that finding those terms may look at in the history, some of them many times.
    pub max_merge_steps: usize,
    /// Bytes that jj may read for one path in one merge or diff: the versions of a file or of a
    /// directory's listing on all sides.
    pub max_merge_path_bytes: u64,
    /// Bytes that jj may hold for one merge or diff: the files of a merge, the folders with their
    /// paths, or the tables to compare the lines of a file, each for itself.
    pub max_merge_bytes: u64,
    /// Steps of comparing the lines of the versions of one file, each about a nanosecond
    /// (`crate::server::repo::lines`).
    pub max_line_steps: u64,
    /// A merge or diff that holds more than this many bytes at once waits for one of
    /// `large_merges` permits.
    pub large_merge_bytes: u64,
    /// Such merges and diffs running at once in the process. One project can't have all of them,
    /// and visitors leave one to users, also in each project that may have more than one.
    pub large_merges: usize,
    /// Largest page of a revset evaluation.
    pub revset_page_rows: usize,
    /// How long a revset resolution or evaluation may run, and a diff or a conflict read.
    pub revset_timeout: std::time::Duration,
    /// Bytes of a file's content that a files view or a README carries. Only that much of a
    /// longer file is decoded.
    pub max_file_text: usize,
    /// Entries of a directory that a listing carries; the rest are dropped.
    pub max_dir_entries: usize,
    /// Conflicted paths of a commit that a listing carries; the rest are dropped.
    pub max_conflicted_paths: usize,
    /// Changed files that a diff lists; the rest are only counted.
    pub max_diff_files: usize,
    /// Longest patch of one file that a diff carries.
    pub max_patch_bytes: usize,
    /// Bytes of all the patches and conflicts that a diff carries together; the files after that
    /// have none.
    pub max_diff_bytes: usize,
    /// Largest content of a file's side (a file, or the terms of a conflict together) that a
    /// diff or a conflict reads; a larger one is too large, and is not decoded.
    pub max_diff_side_bytes: u64,
    /// Lines of conflict regions that a conflict carries, and that all the conflicts of one
    /// diff carry together.
    pub max_conflict_lines: usize,
    /// Bytes of Markdown files that a search reads of one version of a wiki. It reads files of at
    /// most `max_file_text`, which is what a page shows.
    pub wiki_search_bytes: u64,
    /// How long a search reads the pages of a wiki before it answers with what it has.
    pub wiki_search_time: std::time::Duration,
    /// Memory of the texts of wikis that are kept for the next search, for all projects together.
    pub wiki_text_cache_bytes: usize,
    /// Bytes that the objects of one uploaded pack may have together, decoded.
    pub max_pack_decoded: u64,
    /// Objects in one uploaded pack.
    pub max_pack_objects: u64,
    /// Bytes of the commits in one uploaded pack: its index keeps them.
    pub max_pack_commits: u64,
    /// Bytes of memory for the pack indexes of one project, for those of the unpublished packs that
    /// one request names, and for that of an upload with its base packs, by the estimate of
    /// [`index_memory`](crate::server::index_memory). All loaded projects together may have one and a
    /// half times as much ([`IndexRoom`]), and all unpublished packs one and a quarter
    /// ([`Work::admit_index`]). Up to four times the limit is in use at any time, as a push takes
    /// the same once more while it is checked and published.
    pub max_index: u64,
    /// Bytes of all the packs together that a user uploaded and no push published.
    pub upload_quota: u64,
    /// Uploads, pushes, proposals and scratch runs of one user that run at once
    /// ([`crate::server::work`]).
    pub user_uploads: usize,
    /// Fetches of one user that the server works on for this client alone, at once. Those that get
    /// a stored clone, or wait for a shared one, don't count.
    pub user_fetches: usize,
    /// Packs that are decoded, and pushes that are checked, at once in the process.
    pub ingest_jobs: usize,
    /// Threads that build packs for Git clients at once.
    pub pack_jobs: usize,
    /// Clone snapshots that are built at once in the process. Each takes up to `clone_cache_max`
    /// bytes of the data directory. Past it, clones are streamed.
    pub clone_builds: usize,
    /// How long a build goes on after its last client left, for one that comes back.
    pub clone_build_kept: std::time::Duration,
    /// How long a client waits for a clone snapshot before the clone is streamed to it instead.
    /// `shl` leaves when it gets nothing for a minute.
    pub clone_wait: std::time::Duration,
}

impl Default for Limits {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        Self {
            max_pack_size: 1 << 30,
            max_inline_pack_size: 8 << 20,
            max_object_size: 512 << 20,
            compression_level: shelter_proto::pack::DEFAULT_COMPRESSION_LEVEL,
            ingest_cache_bytes: 128 << 20,
            whole_pack_cache_limit: 32 << 20,
            cache_bytes: 512 << 20,
            compact_min_packs: 32,
            compact_max_pack_size: 64 << 20,
            compact_max_total: 512 << 20,
            clone_cache_max: 256 << 20,
            jj_scratch_bytes: 64 << 20,
            jj_loaded_ops: 4,
            jj_jobs: 32,
            jj_project_jobs: 4,
            visitor_renders: 12,
            visitor_sign_ins: 4,
            visitor_reads: 16,
            visitor_project_reads: 2,
            visitor_page_bytes: 128 << 20,
            visitor_transfers: 16,
            visitor_idle: std::time::Duration::from_secs(120),
            visitor_body_bytes: 64 << 20,
            visitor_body_time: std::time::Duration::from_secs(60),
            max_merge_terms: 4_000,
            max_merge_steps: 10_000_000,
            max_merge_path_bytes: 64 << 20,
            max_merge_bytes: 256 << 20,
            max_line_steps: 2_000_000_000,
            large_merge_bytes: 32 << 20,
            large_merges: 3,
            revset_page_rows: 1000,
            revset_timeout: std::time::Duration::from_secs(10),
            max_file_text: 1 << 20,
            max_dir_entries: 10_000,
            max_conflicted_paths: 1_000,
            max_diff_files: 500,
            max_patch_bytes: 512 << 10,
            max_diff_bytes: 8 << 20,
            max_diff_side_bytes: 8 << 20,
            max_conflict_lines: 20_000,
            wiki_search_bytes: 16 << 20,
            wiki_search_time: std::time::Duration::from_secs(5),
            wiki_text_cache_bytes: 128 << 20,
            max_pack_decoded: 16 << 30,
            max_pack_objects: 1_000_000,
            max_pack_commits: 256 << 20,
            max_index: 1 << 30,
            upload_quota: 128 << 30,
            user_uploads: 2,
            user_fetches: 16,
            ingest_jobs: (cores / 4).clamp(1, 4),
            pack_jobs: (cores / 2).max(1),
            clone_builds: 8,
            clone_build_kept: std::time::Duration::from_secs(5 * 60),
            clone_wait: std::time::Duration::from_secs(15),
        }
    }
}

impl Limits {
    /// The defaults for a process that may use `memory` bytes, `cache_bytes` of them for the caches.
    pub fn for_memory(memory: u64, cache_bytes: usize) -> Self {
        let limits = Self::default();
        let started = limits.ingest_jobs * STARTED;
        // A sixteenth of the memory for the delta bases of all uploads that are decoded.
        let ingest_cache = memory / 16 / started as u64;
        let ingest_cache_bytes = ingest_cache.clamp(16 << 20, 128 << 20) as usize;
        let caches = (cache_bytes + started * ingest_cache_bytes) as u64;
        // Up to four times that is in use, which leaves a fifth for all else.
        let max_index = (memory.saturating_sub(caches) / 5).max(64 << 20);
        Self {
            cache_bytes,
            ingest_cache_bytes,
            max_index,
            ..limits
        }
    }
}

#[derive(Debug)]
pub struct PackMeta {
    pub id: String,
    /// Size of the pack inside the file.
    pub size: u64,
    /// Where the pack starts inside the file, after the index.
    pub data_offset: u64,
    /// Bytes of memory that the index takes ([`index_memory`](crate::server::index_memory)).
    pub memory: u64,
}

#[derive(Clone, Debug)]
pub struct ObjLoc {
    pub pack: Arc<PackMeta>,
    /// The self-contained (raw or zstd) frame.
    pub offset: u64,
    pub len: u32,
    pub encoding: Encoding,
    /// The delta frame the pusher sent, if any. In a box, as most objects of most projects have
    /// none, and there is one of these for each object.
    pub delta: Option<Box<DeltaLoc>>,
}

/// A stored delta frame, forwarded verbatim to receivers that have `base`.
#[derive(Clone, Debug)]
pub struct DeltaLoc {
    pub base: Bytes,
    pub offset: u64,
    pub len: u32,
}

/// What [`Project::frame_header`] reads of a self-contained frame.
struct Header {
    encoding: Encoding,
    /// Size of the decoded payload.
    size: u64,
    data_len: u64,
    /// Bytes of the header, before the data.
    len: usize,
}

/// The storage format written by this version (see `ProjectConfig`): 2 keeps
/// records in SQLite and pack files in Treat Assets.
pub const STORAGE_VERSION: u32 = 2;

/// The start of the description of the operation that records a move, followed by the old path.
pub const MOVE_PREFIX: &str = "move project from ";

/// The `client` of the operations the server writes on its own (compaction, releases, the
/// first commit of a new project).
pub const SERVER_CLIENT: &str = "shelter-server";

pub type ObjKey = (ObjectKind, Bytes);

/// Bytes of a tree that take about a millisecond to decode.
const LARGE_TREE: usize = 64 << 10;

/// Pack indexes that the load of a project reads at once.
const INDEX_READS: usize = 8;

/// How many refused rebases the server remembers.
const REFUSED_REBASES: std::num::NonZeroUsize = std::num::NonZeroUsize::new(4096).unwrap();

/// Caches shared by every project in the process, so that memory use is
/// bounded by one budget no matter how many projects are served.
pub struct Caches {
    /// Decoded object payloads.
    payloads: ByteLru<(u64, ObjectKind, Bytes)>,
    /// Whole small packs (saves one storage request per object on S3).
    pack_bytes: ByteLru<(u64, String)>,
    /// Decoded trees, used heavily by the planner.
    trees: ByteLru<(u64, Bytes), Arc<pb::Tree>>,
    /// The memoized reads of [`crate::server::reads`], keyed by project operation.
    pub(crate) reads: crate::server::cache::ReadCache,
    /// The budget of the jj scratch sessions.
    pub(crate) scratch: Arc<ScratchBudget>,
    /// The half of it that visitors may use.
    pub(crate) visitor_scratch: Arc<ScratchBudget>,
    /// Permits of the jj jobs of the process.
    pub(crate) jj_jobs: Arc<tokio::sync::Semaphore>,
    /// Permits of the merges and diffs that hold much in memory ([`Limits::large_merges`]).
    pub(crate) large_merges: Arc<LargeMerges>,
    /// The stacks whose rebase turned out too complex, by target, head, and number of commits, which
    /// tells whether some landed before: that depends on nothing else.
    pub(crate) refused_rebases: Mutex<LruCache<(CommitId, CommitId, usize), TooComplex>>,
    /// The limits of visitors ([`crate::server::visitors`]): the renders of their pages,
    pub(crate) visitor_renders: Arc<tokio::sync::Semaphore>,
    /// those of the pages to sign in,
    pub(crate) visitor_sign_ins: Arc<tokio::sync::Semaphore>,
    /// their reads,
    pub(crate) visitor_reads: Arc<tokio::sync::Semaphore>,
    /// those of each project,
    pub(crate) visitor_projects: ProjectReads,
    /// their protocol, Git, and REST requests,
    pub(crate) visitor_transfers: Arc<tokio::sync::Semaphore>,
    /// the bytes of their pages that wait to be read,
    pub(crate) visitor_page_bytes: Arc<tokio::sync::Semaphore>,
    /// and the bytes of the bodies of these.
    pub(crate) visitor_body_bytes: Arc<tokio::sync::Semaphore>,
    /// The pages of visitors.
    pub(crate) pages: crate::server::page_cache::PageCache,
    /// The texts of wikis, for their search.
    pub(crate) wiki_texts: crate::server::wiki_search::WikiTexts,
    /// The limits of uploads and packs.
    pub(crate) work: Work,
    /// The checks of pushed packs. A project may be unloaded before the client asks again.
    pub(crate) checks: Checks,
    /// The room of the indexes of loaded projects.
    indexes: Arc<IndexRoom>,
    /// The loaded projects, of which [`Caches::make_room`] unloads some. The registry has them.
    projects: Weak<tokio::sync::Mutex<Loaded>>,
}

/// How long the load of a project waits for others to be out of use.
const LOAD_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Counts the memory of the pack indexes of all loaded projects ([`PackMeta::memory`]), those of
/// their hidden refs included. Whatever adds to them takes room first: a load, a hidden ref, a push
/// before it is published, and a refresh.
struct IndexRoom {
    used: AtomicU64,
    most: u64,
}

/// What something takes of an [`IndexRoom`].
pub(crate) struct IndexShare {
    room: Arc<IndexRoom>,
    bytes: AtomicU64,
}

impl IndexShare {
    fn new(room: &Arc<IndexRoom>) -> Self {
        Self {
            room: room.clone(),
            bytes: AtomicU64::new(0),
        }
    }

    /// Takes `bytes` more, if there is room.
    fn try_add(&self, bytes: u64) -> bool {
        let more = |used: u64| used.checked_add(bytes).filter(|sum| *sum <= self.room.most);
        let added = (self.room.used)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, more)
            .is_ok();
        if added {
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        added
    }

    /// Takes `bytes` in all, even if there is no room.
    fn set(&self, bytes: u64) {
        self.room.used.fetch_add(bytes, Ordering::Relaxed);
        let old = self.bytes.swap(bytes, Ordering::Relaxed);
        self.room.used.fetch_sub(old, Ordering::Relaxed);
    }
}

impl Drop for IndexShare {
    fn drop(&mut self) {
        self.set(0);
    }
}

/// How the caches of project data share [`Limits::cache_bytes`].
struct CacheShares {
    packs: usize,
    payloads: usize,
    trees: usize,
    reads: usize,
}

impl CacheShares {
    fn of(budget: usize) -> Self {
        let sixteenth = budget / 16;
        Self {
            packs: 6 * sixteenth,
            payloads: 4 * sixteenth,
            trees: 3 * sixteenth,
            reads: 3 * sixteenth,
        }
    }
}

impl Caches {
    fn new(limits: &Limits, projects: &Arc<tokio::sync::Mutex<Loaded>>) -> Self {
        let shares = CacheShares::of(limits.cache_bytes);
        let permits = |count| Arc::new(tokio::sync::Semaphore::new(count));
        Self {
            payloads: ByteLru::new(shares.payloads),
            pack_bytes: ByteLru::new(shares.packs),
            trees: ByteLru::new(shares.trees),
            reads: crate::server::cache::ReadCache::new(shares.reads),
            scratch: Arc::new(ScratchBudget::new(limits.jj_scratch_bytes)),
            visitor_scratch: Arc::new(ScratchBudget::new(limits.jj_scratch_bytes / 2)),
            jj_jobs: permits(limits.jj_jobs.max(1)),
            large_merges: Arc::new(LargeMerges::new(limits.large_merges.max(1))),
            refused_rebases: Mutex::new(LruCache::new(REFUSED_REBASES)),
            visitor_renders: permits(limits.visitor_renders),
            visitor_sign_ins: permits(limits.visitor_sign_ins),
            visitor_reads: permits(limits.visitor_reads),
            visitor_projects: ProjectReads::new(limits.visitor_project_reads),
            visitor_page_bytes: permits(limits.visitor_page_bytes),
            visitor_transfers: permits(limits.visitor_transfers),
            visitor_body_bytes: permits(limits.visitor_body_bytes),
            pages: crate::server::page_cache::PageCache::new(),
            wiki_texts: crate::server::wiki_search::WikiTexts::new(limits.wiki_text_cache_bytes),
            work: Work::new(limits),
            checks: Checks::default(),
            indexes: Arc::new(IndexRoom {
                used: AtomicU64::new(0),
                most: limits.max_index + limits.max_index / 2,
            }),
            projects: Arc::downgrade(projects),
        }
    }

    /// Takes `bytes` more for `share`, from hidden refs and projects that nobody uses if there is no
    /// room. `false` if that is not enough.
    async fn make_room(&self, share: &IndexShare, bytes: u64) -> bool {
        while !share.try_add(bytes) {
            let Some(projects) = self.projects.upgrade() else {
                return false;
            };
            let mut projects = projects.lock().await;
            // A hidden ref is soon read again.
            let hidden: Vec<Arc<Overlay>> = projects
                .values()
                .flat_map(|project| project.take_unused_hidden())
                .collect();
            let oldest = projects
                .iter()
                .filter(|(_, project)| hidden.is_empty() && Arc::strong_count(project) == 1)
                .max_by_key(|(_, project)| project.idle_millis())
                .map(|(key, _)| key.clone());
            let unused = oldest.and_then(|key| projects.remove(&key));
            // Freeing one takes a while.
            drop(projects);
            if let Some(project) = unused {
                tracing::info!(project = %project.key, "unloading a project to make room");
            } else if hidden.is_empty() {
                return false;
            }
        }
        true
    }

    /// [`Caches::make_room`] that waits for others to be out of use, at most [`LOAD_WAIT`].
    async fn wait_for_room(&self, bytes: u64) -> ApiResult<IndexShare> {
        let share = IndexShare::new(&self.indexes);
        let start = std::time::Instant::now();
        while !self.make_room(&share, bytes).await {
            if start.elapsed() >= LOAD_WAIT {
                return Err(projects_busy());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Ok(share)
    }
}

/// Objects and commits from packs that were uploaded but not yet published
/// by a push.
#[derive(Default)]
pub struct Overlay {
    pub objects: HashMap<ObjKey, ObjLoc>,
    pub commits: HashMap<Bytes, Arc<pb::Commit>>,
    pub packs: Vec<Arc<PackMeta>>,
    /// Its room ([`Work::admit_index`]).
    room: Option<OwnedSemaphorePermit>,
    /// The share of the packs of hidden refs, which stay loaded.
    share: Option<IndexShare>,
}

impl Overlay {
    /// Adds an unpublished pack (no-op if it is already part of the overlay).
    fn add(&mut self, index: StoredIndex) -> ApiResult<()> {
        if self.contains_pack(&index.meta.id) {
            return Ok(());
        }
        let (meta, parts) = index.parts();
        let meta = Arc::new(meta);
        for part in parts {
            match part? {
                IndexPart::Object(entry) => {
                    let (key, loc) = location(&meta, entry)?;
                    self.objects.entry(key).or_insert(loc);
                }
                IndexPart::Commit(id, commit) => {
                    self.commits.entry(id).or_insert_with(|| Arc::new(commit));
                }
            }
        }
        self.packs.push(meta);
        Ok(())
    }

    /// [`PackMeta::memory`] of its packs.
    pub(crate) fn index_memory(&self) -> u64 {
        self.packs.iter().map(|meta| meta.memory).sum()
    }

    fn contains_pack(&self, pack_id: &str) -> bool {
        self.packs.iter().any(|meta| meta.id == pack_id)
    }
}

/// The in-memory index of a set of live packs.
struct PackSet {
    objects: HashMap<ObjKey, ObjLoc>,
    graph: CommitGraph,
    packs: HashMap<String, Arc<PackMeta>>,
    /// Its room until a project has it.
    share: IndexShare,
}

/// The pack that a compaction makes of others, whose frames it copies.
struct MergedPack {
    pack: PackBuilder,
    entries: Vec<pb::PackIndexEntry>,
    commits: Vec<pb::IndexedCommit>,
    seen: HashSet<(u32, Bytes)>,
}

impl MergedPack {
    /// `dir` holds the pack until it is stored.
    fn new(dir: &Path) -> ApiResult<Self> {
        Ok(Self {
            pack: PackBuilder::new(dir)?,
            entries: Vec::new(),
            commits: Vec::new(),
            seen: HashSet::new(),
        })
    }

    /// Adds the objects of the pack file `file`, whose ID is `id`, that the others lack. Blocks.
    fn add(mut self, id: &str, file: Bytes) -> ApiResult<Self> {
        let (index, pack) = pack_file::split(id, file)?;
        let slice = |start: u64, len: u32| {
            pack.get(start as usize..(start + u64::from(len)) as usize)
                .ok_or_else(|| ApiError::internal(format!("pack {id} is truncated")))
        };
        for mut entry in index.entries {
            if !self.seen.insert((entry.kind, entry.id.clone())) {
                continue;
            }
            let full = slice(entry.offset, entry.length)?;
            entry.offset = self.pack.push_frame(full)?;
            if !entry.delta_base_id.is_empty() {
                let delta = slice(entry.delta_offset, entry.delta_length)?;
                entry.delta_offset = self.pack.push_frame(delta)?;
            }
            self.entries.push(entry);
        }
        self.commits.extend(index.commits);
        Ok(self)
    }
}

/// The commits that the refs of an operation reach.
struct Reached {
    op_seq: u64,
    /// [`CommitGraph::identity`] of the graph whose nodes `nodes` counts.
    graph: u64,
    nodes: Vec<bool>,
}

pub struct Project {
    pub key: ProjectPath,
    pub id: ProjectId,
    pub config: pb::ProjectConfig,
    pub(crate) storage: Arc<Storage>,
    pub(crate) limits: Arc<Limits>,
    objects: RwLock<HashMap<ObjKey, ObjLoc>>,
    graph: RwLock<CommitGraph>,
    op: RwLock<Arc<pb::StoredOperation>>,
    /// The pinned commits as of `op`: the table `shelter_pins` at load, then the pin deltas of
    /// every later operation (see [`apply_pins`]).
    pins: RwLock<Arc<BTreeSet<Bytes>>>,
    /// Serializes pushes and op-log refreshes within this process.
    pub(crate) write_lock: tokio::sync::Mutex<()>,
    /// The builds of clone snapshots.
    pub(crate) clones: CloneBuilds,
    /// Held by a compaction ([`Project::maybe_compact`]).
    compacting: tokio::sync::Mutex<()>,
    /// Process-unique number namespacing this project's cache entries.
    /// Replaced whenever the index is rebuilt, which invalidates them.
    cache_id: AtomicU64,
    caches: Arc<Caches>,
    /// Live packs by ID.
    packs: RwLock<HashMap<String, Arc<PackMeta>>>,
    /// The room of their indexes.
    share: IndexShare,
    /// The packs of hidden refs, each loaded when a read asks for one of its objects
    /// ([`Project::hidden_packs`]), and dropped when another needs the room. Reads by ID find their objects, but nothing else does: they
    /// count as unpublished for uploads, pushes, `has`, revsets and clones.
    hidden: RwLock<Vec<Arc<Overlay>>>,
    /// When this project was last used (ms since the epoch), for idle
    /// eviction by the registry.
    last_used: AtomicI64,
    /// The project's jj repository, a cache on the local disk.
    pub(crate) jj: JjCache,
    /// What the refs of the last operation asked for reach ([`Project::refs_reach`]).
    reached: Mutex<Option<Arc<Reached>>>,
    /// Bytes of payloads decoded from packs ([`Project::decoded_bytes`]).
    decoded_bytes: AtomicU64,
}

fn next_cache_id() -> u64 {
    static NEXT_CACHE_ID: AtomicU64 = AtomicU64::new(0);
    NEXT_CACHE_ID.fetch_add(1, Ordering::Relaxed)
}

/// Validates an object format sent by a client when creating a project.
pub fn validate_object_format(format: &pb::ObjectFormat) -> ApiResult<()> {
    let bad = |message: String| Err(ApiError::bad_request("bad_object_format", message));
    if format.name != shelter_proto::git::FORMAT_NAME {
        return bad(format!("unsupported object format {:?}", format.name));
    }
    let id_len = format.object_id_length as usize;
    if id_len != 20 {
        return bad(format!("unsupported object id length {id_len}"));
    }
    if format.change_id_length != 16 {
        return bad(format!("bad change id length {}", format.change_id_length));
    }
    if format.root_commit_id != [0; 20][..] {
        return bad("the root commit id is not 20 zero bytes".into());
    }
    if format.root_change_id != [0; 16][..] {
        return bad("the root change id is not 16 zero bytes".into());
    }
    let empty_tree = shelter_proto::git::object_id(ObjectKind::Tree, &[], id_len)
        .map_err(|err| ApiError::bad_request("bad_object_format", err.to_string()))?;
    if format.empty_tree_id != empty_tree {
        return bad("empty tree id is not the hash of the empty tree".into());
    }
    Ok(())
}

/// Validates a pack ID (lower-case hex SHA-256 of the stored pack).
pub fn validate_pack_id(pack_id: &str) -> ApiResult<()> {
    if pack_id.len() != 64 || !is_lower_hex(pack_id) {
        return Err(ApiError::bad_request(
            "bad_pack_id",
            format!("invalid pack id {pack_id:?}"),
        ));
    }
    Ok(())
}

/// Where an object of a pack index is.
fn location(meta: &Arc<PackMeta>, entry: pb::PackIndexEntry) -> ApiResult<(ObjKey, ObjLoc)> {
    let kind = u8::try_from(entry.kind)
        .ok()
        .and_then(|kind| ObjectKind::try_from(kind).ok())
        .ok_or_else(|| ApiError::internal("bad kind in pack index"))?;
    let encoding = u8::try_from(entry.encoding)
        .ok()
        .and_then(|encoding| Encoding::try_from(encoding).ok())
        .filter(|e| *e != Encoding::ZstdDelta)
        .ok_or_else(|| ApiError::internal("bad encoding in pack index"))?;
    let delta = (!entry.delta_base_id.is_empty()).then(|| {
        Box::new(DeltaLoc {
            base: entry.delta_base_id,
            offset: entry.delta_offset,
            len: entry.delta_length,
        })
    });
    let loc = ObjLoc {
        pack: meta.clone(),
        offset: entry.offset,
        len: entry.length,
        encoding,
        delta,
    };
    Ok(((kind, entry.id), loc))
}

impl Project {
    fn new(
        key: ProjectPath,
        id: ProjectId,
        config: pb::ProjectConfig,
        (op, pins): (pb::StoredOperation, BTreeSet<Bytes>),
        storage: Arc<Storage>,
        limits: Arc<Limits>,
        caches: Arc<Caches>,
    ) -> Self {
        let format = config.object_format.clone().unwrap_or_default();
        let jj = JjCache::new(
            storage.jj_dir(id),
            limits.jj_loaded_ops,
            limits.jj_project_jobs,
        );
        Self {
            key,
            id,
            config,
            storage,
            limits,
            objects: RwLock::new(HashMap::new()),
            graph: RwLock::new(CommitGraph::new(
                format.root_commit_id,
                format.empty_tree_id,
            )),
            op: RwLock::new(Arc::new(op)),
            pins: RwLock::new(Arc::new(pins)),
            write_lock: tokio::sync::Mutex::new(()),
            clones: CloneBuilds::default(),
            compacting: tokio::sync::Mutex::new(()),
            cache_id: AtomicU64::new(next_cache_id()),
            share: IndexShare::new(&caches.indexes),
            caches,
            packs: RwLock::new(HashMap::new()),
            hidden: RwLock::default(),
            last_used: AtomicI64::new(now_millis()),
            jj,
            reached: Mutex::new(None),
            decoded_bytes: AtomicU64::new(0),
        }
    }

    /// Loads a project from storage. Returns `None` if it doesn't exist.
    async fn load(
        storage: Arc<Storage>,
        key: ProjectPath,
        limits: Arc<Limits>,
        caches: Arc<Caches>,
    ) -> ApiResult<Option<Self>> {
        let Some(config) = storage.project(&key).await? else {
            return Ok(None);
        };
        if config.storage_version != STORAGE_VERSION {
            return Err(ApiError::internal(format!(
                "project {key} has storage version {}; this server reads version \
                 {STORAGE_VERSION}",
                config.storage_version
            )));
        }
        let id = ProjectId::from_bytes(&config.project_id)
            .ok_or_else(|| ApiError::internal(format!("project {key} has a bad project_id")))?;
        let Some(state) = storage.latest_op_with_pins(id).await? else {
            return Err(ApiError::internal(format!(
                "project {key} has no readable operation"
            )));
        };
        let project = Self::new(key, id, config, state, storage, limits, caches);
        let packs = project.current_op().packs.clone();
        let heads = project.open_indexes(&packs).await?;
        let memory = heads.iter().map(IndexHead::memory).sum::<u64>();
        let most = project.caches.indexes.most;
        if memory > most {
            // Before anything makes room, as it would never be enough.
            return Err(ApiError::internal(format!(
                "project {} is too large for this server: its commits and object lists need {} MiB \
                 of memory, and all projects together may have {}; raise --max-index-mib, or run \
                 shelter-server prune",
                project.key,
                memory.div_ceil(1 << 20),
                most >> 20
            )));
        }
        let share = project.caches.wait_for_room(memory).await?;
        project.install(project.load_pack_set(heads, share).await?);
        tracing::info!(
            project = %project.key,
            op = project.current_op().seq,
            packs = packs.len(),
            commits = project.graph.read().commit_count() - 1,
            "loaded project"
        );
        Ok(Some(project))
    }

    pub async fn create(
        storage: Arc<Storage>,
        key: ProjectPath,
        request: pb::CreateProjectRequest,
        limits: Arc<Limits>,
        caches: Arc<Caches>,
    ) -> ApiResult<Self> {
        let format = request
            .object_format
            .ok_or_else(|| ApiError::bad_request("bad_object_format", "missing object format"))?;
        validate_object_format(&format)?;
        let default_bookmark = validate_default_bookmark(request.default_bookmark)?;
        validate_description(&request.description)?;
        let mut project_id = [0u8; 16];
        getrandom::fill(&mut project_id).map_err(ApiError::internal)?;
        let config = pb::ProjectConfig {
            storage_version: STORAGE_VERSION,
            object_format: Some(format),
            default_bookmark,
            description: request.description,
            created_at_millis: now_millis(),
            project_id: Bytes::copy_from_slice(&project_id),
        };
        let op = pb::StoredOperation {
            seq: 0,
            timestamp_millis: config.created_at_millis,
            description: "create project".into(),
            client: String::new(),
            view: Some(pb::View::default()),
            ..Default::default()
        };
        if !storage.create_project(&key, &config, &op).await? {
            return Err(ApiError::conflict(
                error_code::PROJECT_EXISTS,
                format!("project {key} already exists"),
            ));
        }
        let id = ProjectId::new(project_id);
        Ok(Self::new(
            key,
            id,
            config,
            (op, BTreeSet::new()),
            storage,
            limits,
            caches,
        ))
    }

    pub fn format(&self) -> &pb::ObjectFormat {
        self.config
            .object_format
            .as_ref()
            .expect("validated on load/create")
    }

    pub fn id_len(&self) -> usize {
        self.format().object_id_length as usize
    }

    pub fn root_commit_id(&self) -> Bytes {
        self.format().root_commit_id.clone()
    }

    pub fn empty_tree_id(&self) -> Bytes {
        self.format().empty_tree_id.clone()
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// The caches and jj limits shared by every project of the process.
    pub(crate) fn caches(&self) -> &Arc<Caches> {
        &self.caches
    }

    pub fn current_op(&self) -> Arc<pb::StoredOperation> {
        self.op.read().clone()
    }

    /// The commits pinned for proposal history as of [`Project::current_op`]; prune keeps them.
    pub fn pinned_commits(&self) -> Arc<BTreeSet<Bytes>> {
        self.pins.read().clone()
    }

    pub fn current_view(&self) -> pb::View {
        self.current_op().view.clone().unwrap_or_default()
    }

    pub fn info(&self) -> pb::ProjectInfo {
        project_info(&self.key, &self.config, self.current_op().seq)
    }

    pub fn with_graph<T>(&self, f: impl FnOnce(&CommitGraph) -> T) -> T {
        f(&self.graph.read())
    }

    /// Whether a bookmark, a tag, or a proposal ref has `commit` in its history now. Everyone who
    /// may read the project can fetch what they reach.
    pub fn refs_reach(&self, commit: &[u8]) -> bool {
        let op = self.current_op();
        self.with_graph(|graph| {
            let Some(node) = graph.lookup(commit) else {
                return false;
            };
            let mut reached = self.reached.lock();
            let current = reached
                .as_ref()
                .filter(|reached| (reached.op_seq, reached.graph) == (op.seq, graph.identity()));
            let current = match current {
                Some(current) => current.clone(),
                None => {
                    let refs = op.view.iter().flat_map(|view| {
                        (view.bookmarks.iter())
                            .chain(&view.tags)
                            .chain(&view.proposals)
                    });
                    let heads = refs
                        .filter_map(|named| named.target.as_ref())
                        .flat_map(|target| target.added_ids())
                        .filter_map(|id| graph.lookup(id));
                    let new = Arc::new(Reached {
                        op_seq: op.seq,
                        graph: graph.identity(),
                        nodes: graph.ancestors(heads),
                    });
                    *reached = Some(new.clone());
                    new
                }
            };
            // A commit that came after the operation is none of its history.
            current
                .nodes
                .get(node as usize)
                .is_some_and(|reached| *reached)
        })
    }

    fn cache_id(&self) -> u64 {
        self.cache_id.load(Ordering::Relaxed)
    }

    fn payload_key(&self, kind: ObjectKind, id: &[u8]) -> (u64, ObjectKind, Bytes) {
        (self.cache_id(), kind, Bytes::copy_from_slice(id))
    }

    /// Changes when the index and graph are rebuilt from a pack list that dropped packs, which
    /// may have removed commits. The memoized reads of [`crate::server::cache::ReadCache`] key
    /// their entries by it, so an entry from before a rebuild never answers again.
    pub fn index_generation(&self) -> u64 {
        self.cache_id()
    }

    /// Picks up operations written by other server processes. Skipped if
    /// another task in this process is currently updating the project.
    pub async fn refresh(&self) -> ApiResult<()> {
        let Ok(_guard) = self.write_lock.try_lock() else {
            return Ok(());
        };
        self.refresh_locked().await
    }

    /// Like [`Project::refresh`], but the caller must hold `write_lock`.
    ///
    /// Operations that only add packs are applied incrementally. An
    /// operation that drops packs (compaction or prune by another process)
    /// may remove objects and commits, so the index and graph are rebuilt
    /// from its pack list and this project's cache entries are discarded.
    pub(crate) async fn refresh_locked(&self) -> ApiResult<()> {
        let mut rebuild = false;
        let mut current = self.current_op();
        let mut added: Vec<String> = Vec::new();
        let mut pins: Option<BTreeSet<Bytes>> = None;
        while let Some(op) = self.storage.read_op(self.id, current.seq + 1).await? {
            if op.changes.is_empty() && op.description.starts_with(MOVE_PREFIX) {
                // This state serves the old path, which no request may use after the move.
                return Err(ApiError::not_found(
                    error_code::PROJECT_NOT_FOUND,
                    format!("project {} was moved", self.key),
                ));
            }
            let live: HashSet<&String> = op.packs.iter().collect();
            if current.packs.iter().any(|id| !live.contains(id)) {
                rebuild = true;
            }
            added.extend(op.added_packs.iter().cloned());
            if !op.added_pins.is_empty() || !op.removed_pins.is_empty() {
                apply_pins(
                    pins.get_or_insert_with(|| (*self.pinned_commits()).clone()),
                    &op,
                );
            }
            current = Arc::new(op);
        }
        if Arc::ptr_eq(&current, &self.current_op()) {
            return Ok(());
        }
        if rebuild {
            let heads = self.open_indexes(&current.packs).await?;
            let share = self.room_or_unload(&heads).await?;
            let set = self.load_pack_set(heads, share).await?;
            self.install(set);
            self.cache_id.store(next_cache_id(), Ordering::Relaxed);
            tracing::info!(project = %self.key, op = current.seq, "rebuilt project index");
        } else {
            let heads = self.open_unpublished(&added).await?;
            let _share = self.room_or_unload(&heads).await?;
            self.apply_overlay(self.read_unpublished(heads).await?)?;
        }
        *self.op.write() = current;
        if let Some(pins) = pins {
            *self.pins.write() = Arc::new(pins);
        }
        Ok(())
    }

    pub async fn read_op(&self, seq: u64) -> ApiResult<Option<pb::StoredOperation>> {
        self.storage.read_op(self.id, seq).await
    }

    /// Reads the index of a stored pack (published or not).
    pub async fn load_pack_index(&self, pack_id: &str) -> ApiResult<(PackMeta, pb::PackIndex)> {
        self.read_index(self.open_index(pack_id).await?)
            .await?
            .decode()
    }

    /// Whether the stored pack `pack_id` has the commit `id`.
    pub(crate) async fn pack_has_commit(&self, pack_id: &str, id: &[u8]) -> ApiResult<bool> {
        let index = self.read_index(self.open_index(pack_id).await?).await?;
        for part in index.parts().1 {
            if matches!(part?, IndexPart::Commit(commit, _) if commit == id) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn open_index(&self, pack_id: &str) -> ApiResult<IndexHead> {
        validate_pack_id(pack_id)?;
        match IndexHead::open(&self.storage, self.id, pack_id).await? {
            Some(head) => Ok(head),
            None => Err(self.unless_deleted(unknown_pack(pack_id)).await),
        }
    }

    async fn read_index(&self, head: IndexHead) -> ApiResult<StoredIndex> {
        let pack_id = head.pack_id().to_owned();
        match head.read(&self.storage, self.id).await? {
            Some(index) => Ok(index),
            None => Err(self.unless_deleted(unknown_pack(&pack_id)).await),
        }
    }

    /// [`PackMeta::memory`] of the live packs.
    fn index_memory(&self) -> u64 {
        self.packs.read().values().map(|meta| meta.memory).sum()
    }

    /// Refuses to publish `overlay` if the project could then grow too large to load.
    pub(crate) fn check_index(&self, overlay: &Overlay) -> ApiResult<()> {
        let most = self.limits.max_index;
        if !overlay.packs.is_empty() && self.index_memory() + overlay.index_memory() > most {
            return Err(self.too_much_index());
        }
        Ok(())
    }

    fn too_much_index(&self) -> ApiError {
        ApiError::too_large(format!(
            "the commits and object lists of the project would need more than {} MiB of memory, the \
             limit of this server (--max-index-mib)",
            self.limits.max_index >> 20
        ))
    }

    /// Gives `err`, the error of a read that found nothing, or `project_not_found` if the
    /// project was deleted while this request was in flight (deleting releases its packs).
    async fn unless_deleted(&self, err: ApiError) -> ApiError {
        match self.storage.project_exists(self.id).await {
            Ok(true) => err,
            Ok(false) => ApiError::not_found(
                error_code::PROJECT_NOT_FOUND,
                format!("project {} was deleted", self.key),
            ),
            Err(check) => check,
        }
    }

    async fn open_indexes(&self, pack_ids: &[String]) -> ApiResult<Vec<IndexHead>> {
        futures::stream::iter(pack_ids.to_vec())
            .map(|pack_id| async move { self.open_index(&pack_id).await })
            .buffered(INDEX_READS)
            .try_collect()
            .await
    }

    /// Room for `heads` beside what the project has, without a wait, as pushes wait for the caller.
    /// If there is none, the project is unloaded: the next request loads it once this state is out
    /// of use.
    async fn room_or_unload(&self, heads: &[IndexHead]) -> ApiResult<IndexShare> {
        let memory = heads.iter().map(IndexHead::memory).sum::<u64>();
        let share = IndexShare::new(&self.caches.indexes);
        let own = self.share.bytes.load(Ordering::Relaxed);
        if own + memory <= self.caches.indexes.most && self.caches.make_room(&share, memory).await {
            return Ok(share);
        }
        if let Some(projects) = self.caches.projects.upgrade() {
            let mut projects = projects.lock().await;
            let this = |project: &Arc<Self>| std::ptr::eq(&**project, self);
            if projects.get(&self.key).is_some_and(this) {
                projects.remove(&self.key);
            }
        }
        tracing::info!(project = %self.key, "unloading a project that has no room to change");
        Err(projects_busy())
    }

    /// Indexes the packs `heads` from scratch, in the room `share`.
    async fn load_pack_set(&self, heads: Vec<IndexHead>, share: IndexShare) -> ApiResult<PackSet> {
        let format = self.format();
        let mut set = PackSet {
            objects: HashMap::new(),
            graph: CommitGraph::new(format.root_commit_id.clone(), format.empty_tree_id.clone()),
            packs: HashMap::new(),
            share,
        };
        let mut commits = Vec::new();
        let mut indexes = futures::stream::iter(heads)
            .map(|head| self.read_index(head))
            .buffered(INDEX_READS);
        // The index of a large pack takes a while to go through, so this runs on blocking threads.
        while let Some(index) = indexes.try_next().await? {
            (set, commits) = tokio::task::spawn_blocking(move || {
                let (meta, parts) = index.parts();
                let meta = Arc::new(meta);
                for part in parts {
                    match part? {
                        IndexPart::Object(entry) => {
                            let (key, loc) = location(&meta, entry)?;
                            set.objects.entry(key).or_insert(loc);
                        }
                        IndexPart::Commit(id, commit) => commits.push((id, Arc::new(commit))),
                    }
                }
                set.packs.insert(meta.id.clone(), meta);
                Ok::<_, ApiError>((set, commits))
            })
            .await
            .map_err(ApiError::internal)??;
        }
        // All commits at once: a pack may hold parents of commits in packs
        // listed before it (compaction appends the merged pack).
        tokio::task::spawn_blocking(move || set.graph.add_commits(commits).map(|_| set))
            .await
            .map_err(ApiError::internal)?
            .map_err(|err| ApiError::internal(format!("corrupt project {}: {err}", self.key)))
    }

    fn install(&self, set: PackSet) {
        *self.graph.write() = set.graph;
        *self.objects.write() = set.objects;
        *self.packs.write() = set.packs;
        self.share.set(self.index_memory());
        drop(set.share);
    }

    /// Adds the packs of `overlay`, which are published now, to the in-memory indexes.
    pub(crate) fn apply_overlay(&self, overlay: Overlay) -> ApiResult<()> {
        self.graph
            .write()
            .add_commits(overlay.commits)
            .map_err(|err| ApiError::internal(format!("corrupt project {}: {err}", self.key)))?;
        let mut objects = self.objects.write();
        for (key, loc) in overlay.objects {
            objects.entry(key).or_insert(loc);
        }
        drop(objects);
        let packs = overlay.packs.into_iter();
        (self.packs.write()).extend(packs.map(|meta| (meta.id.clone(), meta)));
        self.share.set(self.index_memory());
        Ok(())
    }

    pub(crate) fn touch(&self) {
        self.last_used.store(now_millis(), Ordering::Relaxed);
    }

    pub(crate) fn idle_millis(&self) -> i64 {
        now_millis() - self.last_used.load(Ordering::Relaxed)
    }

    /// Runs [`Project::maybe_compact`] in the background, if there is
    /// something to do. Call after a push.
    pub(crate) fn compact_soon(self: &Arc<Self>) {
        if self.current_op().packs.len() <= self.limits.compact_min_packs {
            return;
        }
        let project = self.clone();
        tokio::spawn(async move {
            if let Err(err) = project.maybe_compact().await {
                tracing::warn!(project = %project.key, "compaction failed: {err}");
            }
        });
    }

    /// Merges small packs into one if the project has accumulated too
    /// many (see [`Limits::compact_min_packs`]). Returns the sequence number
    /// of the compaction operation, if one was written.
    ///
    /// Compaction only rewrites the pack list; the view is unchanged. The
    /// merged-away packs stay readable for the superseded grace period
    /// (reads that started earlier can finish), then storage releases them.
    /// Pushes go on while the pack is made and stored, and only wait for the
    /// operation.
    pub async fn maybe_compact(&self) -> ApiResult<Option<u64>> {
        // Another one would merge the same packs.
        let Ok(_turn) = self.compacting.try_lock() else {
            return Ok(None);
        };
        self.refresh().await?;
        let current = self.current_op();
        let limits = &self.limits;
        if current.packs.len() <= limits.compact_min_packs {
            return Ok(None);
        }
        let permit = self.caches.work.compactions.acquire().await;
        let _permit = permit.map_err(ApiError::internal)?;
        let metas: Vec<Arc<PackMeta>> = {
            let packs = self.packs.read();
            current
                .packs
                .iter()
                .filter_map(|id| packs.get(id).cloned())
                .collect()
        };
        let mut candidates: Vec<Arc<PackMeta>> = metas
            .into_iter()
            .filter(|meta| meta.data_offset + meta.size < limits.compact_max_pack_size)
            .collect();
        candidates.sort_by_key(|meta| meta.data_offset + meta.size);
        let (mut total, mut memory) = (0, 0);
        candidates.retain(|meta| {
            total += meta.data_offset + meta.size;
            memory += meta.memory;
            total <= limits.compact_max_total && memory <= limits.max_index / 4
        });
        if candidates.len() < 2 {
            return Ok(None);
        }

        // The merged index is in memory as a whole, and once more while its lists grow.
        let memory: u64 = candidates.iter().map(|meta| meta.memory).sum();
        let _room = self.caches.work.admit_index(2 * memory).await?;

        let blocking = |err: tokio::task::JoinError| ApiError::internal(err);
        let mut merged = MergedPack::new(self.storage.local_dir())?;
        for meta in &candidates {
            let Some((file, _)) = self.storage.read_pack(self.id, &meta.id, None).await? else {
                return Err(self.unless_deleted(missing_pack(&meta.id)).await);
            };
            let id = meta.id.clone();
            let add = move || merged.add(&id, file);
            merged = tokio::task::spawn_blocking(add).await.map_err(blocking)??;
        }
        let (file, index) =
            tokio::task::spawn_blocking(move || merged.pack.finish(merged.entries, merged.commits))
                .await
                .map_err(blocking)??;
        let meta = Arc::new(self.storage.put_pack(self.id, &file, None).await?);
        let pack_id = meta.id.clone();

        // Pushes went on until here.
        let _guard = self.write_lock.lock().await;
        self.refresh_locked().await?;
        let current = self.current_op();
        let merged: HashSet<&str> = candidates.iter().map(|m| m.id.as_str()).collect();
        let live = |id: &&str| current.packs.iter().any(|pack| pack == *id);
        if !merged.iter().all(live) {
            // A prune replaced the packs: the merged one may have what it removed.
            let uploads = std::iter::once(pack_id.as_str());
            self.storage.release_uploads(self.id, uploads).await?;
            return Ok(None);
        }
        let mut packs: Vec<String> = current
            .packs
            .iter()
            .filter(|id| !merged.contains(id.as_str()))
            .cloned()
            .collect();
        packs.push(pack_id.clone());
        let seq = current.seq + 1;
        let op = pb::StoredOperation {
            seq,
            timestamp_millis: now_millis(),
            description: format!("compact {} packs", candidates.len()),
            client: SERVER_CLIENT.into(),
            view: current.view.clone().map(|view| pb::View {
                op_seq: seq,
                ..view
            }),
            packs,
            changes: Vec::new(),
            added_packs: vec![pack_id.clone()],
            ..Default::default()
        };
        if !self.storage.publish_op(self.id, &op).await? {
            // Another server process wrote an operation; try again later.
            return Ok(None);
        }
        // The merged pack holds exactly the objects of the packs it
        // replaces, so point their index entries at it.
        {
            let mut objects = self.objects.write();
            for entry in index.entries {
                let (key, mut loc) = location(&meta, entry)?;
                // An ID shares the bytes of its whole index. The keys stay those of the old ones.
                if let Some(delta) = &mut loc.delta {
                    delta.base = Bytes::copy_from_slice(&delta.base);
                }
                objects.insert(key, loc);
            }
            let mut live = self.packs.write();
            live.retain(|id, _| !merged.contains(id.as_str()));
            live.insert(pack_id.clone(), meta);
        }
        self.share.set(self.index_memory());
        self.set_op(op);
        tracing::info!(project = %self.key, seq, merged = candidates.len(), pack = %pack_id, "compacted packs");
        Ok(Some(seq))
    }

    /// The unpublished ones of the packs that a request names, with room for them: published packs
    /// are skipped, as their objects are indexed already, and unknown ones are `unknown_pack`.
    pub(crate) async fn load_overlay(&self, pack_ids: &[String]) -> ApiResult<Overlay> {
        if pack_ids.len() > MAX_PUSH_PACKS {
            return Err(ApiError::too_large(format!(
                "a request names at most {MAX_PUSH_PACKS} packs"
            )));
        }
        self.load_packs(pack_ids).await
    }

    /// [`Project::load_overlay`] of packs whose number was checked.
    pub(crate) async fn load_packs(&self, pack_ids: &[String]) -> ApiResult<Overlay> {
        let heads = self.open_unpublished(pack_ids).await?;
        let room = self.admit(&heads, 0).await?;
        let mut overlay = self.read_unpublished(heads).await?;
        overlay.room = room;
        Ok(overlay)
    }

    /// The room that [`Project::load_admitted`] of `pack_ids` needs.
    pub(crate) async fn admit_packs(
        &self,
        pack_ids: &[String],
    ) -> ApiResult<Option<OwnedSemaphorePermit>> {
        self.admit(&self.open_unpublished(pack_ids).await?, 0).await
    }

    /// [`Project::admit_packs`] with the room that the project needs for them when they are
    /// published.
    pub(crate) async fn admit_publish(
        &self,
        pack_ids: &[String],
    ) -> ApiResult<(IndexShare, Option<OwnedSemaphorePermit>)> {
        let heads = self.open_unpublished(pack_ids).await?;
        let memory = heads.iter().map(IndexHead::memory).sum::<u64>();
        if memory + self.index_memory() > self.limits.max_index && memory > 0 {
            return Err(self.too_much_index());
        }
        let share = self.caches.wait_for_room(memory).await?;
        Ok((share, self.admit(&heads, 0).await?))
    }

    /// [`Project::load_packs`] for a caller that has the room of the packs
    /// ([`Project::admit_packs`]).
    pub(crate) async fn load_admitted(&self, pack_ids: &[String]) -> ApiResult<Overlay> {
        let heads = self.open_unpublished(pack_ids).await?;
        self.read_unpublished(heads).await
    }

    /// The starts of the unpublished ones of the packs `pack_ids`.
    pub(crate) async fn open_unpublished(&self, pack_ids: &[String]) -> ApiResult<Vec<IndexHead>> {
        let mut heads = Vec::new();
        let mut seen = HashSet::new();
        for pack_id in pack_ids {
            if !self.has_pack(pack_id) && seen.insert(pack_id) {
                heads.push(self.open_index(pack_id).await?);
            }
        }
        Ok(heads)
    }

    /// Room for the packs of `heads` and for `more` bytes of memory. All at once, as those who
    /// have some while they wait for more could wait for each other.
    pub(crate) async fn admit(
        &self,
        heads: &[IndexHead],
        more: u64,
    ) -> ApiResult<Option<OwnedSemaphorePermit>> {
        let most = self.limits.max_index;
        let memory = heads.iter().map(IndexHead::memory).sum::<u64>();
        if memory > most {
            return Err(ApiError::too_large(format!(
                "the commits and object lists of the uploaded packs need more than {} MiB of memory; \
                 push the history in parts",
                most >> 20
            )));
        }
        match memory + more {
            0 => Ok(None),
            memory => Ok(Some(self.caches.work.admit_index(memory.min(most)).await?)),
        }
    }

    /// Reads the packs of `heads`, for whoever has their room.
    pub(crate) async fn read_unpublished(&self, heads: Vec<IndexHead>) -> ApiResult<Overlay> {
        let mut overlay = Overlay::default();
        for head in heads {
            overlay.add(self.read_index(head).await?)?;
        }
        Ok(overlay)
    }

    /// Whether the pack `id` is published.
    pub(crate) fn has_pack(&self, id: &str) -> bool {
        self.packs.read().contains_key(id)
    }

    /// Installs `op`, just published by this process on top of the current operation, and
    /// applies its pin deltas.
    pub(crate) fn set_op(&self, op: pb::StoredOperation) {
        if !op.added_pins.is_empty() || !op.removed_pins.is_empty() {
            let mut pins = (*self.pinned_commits()).clone();
            apply_pins(&mut pins, &op);
            *self.pins.write() = Arc::new(pins);
        }
        *self.op.write() = Arc::new(compact_op(op));
    }

    pub fn locate(&self, kind: ObjectKind, id: &[u8]) -> Option<ObjLoc> {
        self.objects
            .read()
            .get(&(kind, Bytes::copy_from_slice(id)))
            .cloned()
    }

    /// Whether an object can be read by its ID now: a published one, or one of a loaded hidden ref.
    /// [`Project::recall`] looks in the others.
    pub(crate) fn can_read(&self, kind: ObjectKind, id: &[u8]) -> bool {
        self.has_object(kind, id) || self.locate_hidden(kind, id).is_some()
    }

    fn locate_hidden(&self, kind: ObjectKind, id: &[u8]) -> Option<ObjLoc> {
        let hidden = self.hidden.read();
        if hidden.is_empty() {
            return None;
        }
        let key = (kind, Bytes::copy_from_slice(id));
        (hidden.iter()).find_map(|overlay| overlay.objects.get(&key).cloned())
    }

    /// The commit `id` of a hidden ref, whose packs are loaded. `None` if there is no ref to it.
    pub(crate) async fn hidden_commit(&self, id: &[u8]) -> ApiResult<Option<Arc<pb::Commit>>> {
        let loaded = |overlay: &Arc<Overlay>| overlay.commits.get(id).cloned();
        if let Some(commit) = self.hidden.read().iter().find_map(loaded) {
            return Ok(Some(commit));
        }
        let Some(packs) = self.storage.hidden_packs(self.id, id).await? else {
            return Ok(None);
        };
        Ok(loaded(&self.hidden_packs(&packs).await?))
    }

    /// The unpublished ones of `packs`, which hidden refs hold, in memory that all who read them
    /// share. They take room like a project ([`Caches::make_room`]), and leave it when another needs
    /// that and nobody has them.
    pub(crate) async fn hidden_packs(&self, packs: &[String]) -> ApiResult<Arc<Overlay>> {
        let packs: Vec<String> = packs
            .iter()
            .filter(|id| !self.has_pack(id))
            .cloned()
            .collect();
        if packs.is_empty() {
            return Ok(Arc::default());
        }
        let has_all = |overlay: &&Arc<Overlay>| packs.iter().all(|id| overlay.contains_pack(id));
        if let Some(loaded) = self.hidden.read().iter().find(has_all) {
            return Ok(loaded.clone());
        }
        let heads = self.open_unpublished(&packs).await?;
        let memory = heads.iter().map(IndexHead::memory).sum::<u64>();
        let most = self.limits.max_index;
        if memory > most {
            return Err(ApiError::too_large(format!(
                "the commits and object lists of these commits need more than {} MiB of memory",
                most >> 20
            )));
        }
        let share = self.caches.wait_for_room(memory).await?;
        let mut overlay = self.read_unpublished(heads).await?;
        overlay.share = Some(share);
        let overlay = Arc::new(overlay);
        let mut hidden = self.hidden.write();
        // Another request was faster.
        if let Some(loaded) = hidden.iter().find(has_all) {
            return Ok(loaded.clone());
        }
        hidden.push(overlay.clone());
        // The oldest go first.
        let mut all: u64 = hidden.iter().map(|overlay| overlay.index_memory()).sum();
        hidden.retain(|overlay| {
            let keep = all <= most;
            if !keep {
                all -= overlay.index_memory();
            }
            keep
        });
        Ok(overlay)
    }

    /// Loads the hidden ref that has the object `id` of one of `kinds`, which is neither published nor
    /// in a loaded one, and gives its kind. jj remembers commits and trees, and asks for what is below
    /// them long after the packs left the memory.
    pub(crate) async fn recall(
        &self,
        kinds: &[ObjectKind],
        id: &[u8],
    ) -> ApiResult<Option<(ObjectKind, ObjLoc)>> {
        for hidden in self.storage.hidden_refs(self.id).await? {
            let overlay = self.hidden_packs(&hidden.packs).await?;
            for &kind in kinds {
                let key = (kind, Bytes::copy_from_slice(id));
                if let Some(loc) = overlay.objects.get(&key) {
                    return Ok(Some((kind, loc.clone())));
                }
            }
        }
        Ok(None)
    }

    /// Forgets the loaded packs that no hidden ref holds any more.
    pub(crate) async fn forget_hidden(&self) -> ApiResult<()> {
        let held = self.storage.held_packs(self.id).await?;
        let held =
            |overlay: &Arc<Overlay>| overlay.packs.iter().all(|meta| held.contains(&meta.id));
        self.hidden.write().retain(held);
        Ok(())
    }

    /// Takes the hidden refs that nobody reads.
    fn take_unused_hidden(&self) -> Vec<Arc<Overlay>> {
        let mut hidden = self.hidden.write();
        let unused = |overlay: &mut Arc<Overlay>| Arc::strong_count(overlay) == 1;
        hidden.extract_if(.., unused).collect()
    }

    /// The published object, or else that of a hidden ref.
    async fn locate_any(
        &self,
        overlay: Option<&Overlay>,
        kind: ObjectKind,
        id: &[u8],
    ) -> ApiResult<ObjLoc> {
        let loaded = self.locate_in(overlay, kind, id);
        if let Some(loc) = loaded.or_else(|| self.locate_hidden(kind, id)) {
            return Ok(loc);
        }
        let hidden = self.recall(&[kind], id).await?;
        hidden
            .map(|(_, loc)| loc)
            .ok_or_else(|| object_not_found(kind, id))
    }

    pub(crate) fn locate_in(
        &self,
        overlay: Option<&Overlay>,
        kind: ObjectKind,
        id: &[u8],
    ) -> Option<ObjLoc> {
        self.locate(kind, id).or_else(|| {
            overlay.and_then(|overlay| {
                overlay
                    .objects
                    .get(&(kind, Bytes::copy_from_slice(id)))
                    .cloned()
            })
        })
    }

    /// True if the object is published (or implicitly present).
    pub fn has_object(&self, kind: ObjectKind, id: &[u8]) -> bool {
        self.has_object_in(None, kind, id)
    }

    pub fn has_object_in(&self, overlay: Option<&Overlay>, kind: ObjectKind, id: &[u8]) -> bool {
        match kind {
            ObjectKind::Tree if id == self.format().empty_tree_id => true,
            ObjectKind::Commit if id == self.format().root_commit_id => true,
            _ => self.locate_in(overlay, kind, id).is_some(),
        }
    }

    pub async fn read_frame_bytes(&self, loc: &ObjLoc) -> ApiResult<Bytes> {
        self.read_pack_range(&loc.pack, loc.offset, loc.len).await
    }

    /// Reads bytes of a stored pack (`offset` is relative to the pack): from
    /// the whole-pack cache for small packs, with a ranged read otherwise.
    pub async fn read_pack_range(
        &self,
        pack: &PackMeta,
        offset: u64,
        len: u32,
    ) -> ApiResult<Bytes> {
        let start = offset as usize;
        let end = start + len as usize;
        if pack.size <= self.limits.whole_pack_cache_limit {
            let cache_key = (self.cache_id(), pack.id.clone());
            let bytes = match self.caches.pack_bytes.get(&cache_key) {
                Some(bytes) => bytes,
                None => {
                    let bytes = self
                        .read_stored(&pack.id, pack.data_offset..pack.data_offset + pack.size)
                        .await?;
                    self.caches.pack_bytes.insert(cache_key, bytes.clone());
                    bytes
                }
            };
            if end > bytes.len() {
                return Err(ApiError::internal(format!("pack {} is truncated", pack.id)));
            }
            // A slice would keep the whole pack in memory for as long as its reader needs it.
            return Ok(Bytes::copy_from_slice(&bytes[start..end]));
        }
        let offset = pack.data_offset + offset;
        self.read_stored(&pack.id, offset..offset + u64::from(len))
            .await
    }

    /// Reads a byte range of a pack file, which must lie inside the file.
    async fn read_stored(&self, pack_id: &str, range: std::ops::Range<u64>) -> ApiResult<Bytes> {
        let len = range.end - range.start;
        let Some((bytes, _)) = self
            .storage
            .read_pack(self.id, pack_id, Some(range))
            .await?
        else {
            return Err(self.unless_deleted(missing_pack(pack_id)).await);
        };
        if bytes.len() as u64 != len {
            return Err(ApiError::internal(format!("pack {pack_id} is truncated")));
        }
        Ok(bytes)
    }

    /// Reads and decodes an object's payload (the raw Git object body): one
    /// read of its full frame and at most one decompression.
    pub async fn read_payload(
        &self,
        overlay: Option<&Overlay>,
        kind: ObjectKind,
        id: &[u8],
    ) -> ApiResult<Bytes> {
        if kind == ObjectKind::Tree && id == self.format().empty_tree_id {
            return Ok(Bytes::new());
        }
        let key = self.payload_key(kind, id);
        if let Some(payload) = self.caches.payloads.get(&key) {
            return Ok(payload);
        }
        let loc = self.locate_any(overlay, kind, id).await?;
        let frame_bytes = self.read_frame_bytes(&loc).await?;
        let payload = self.decode_full_frame(&frame_bytes, &loc, kind, id)?;
        self.caches.payloads.insert(key, payload.clone());
        Ok(payload)
    }

    /// [`Project::read_payload`] of an object of at most `max` bytes; `None` for a larger one, of
    /// which nothing is decompressed.
    pub(crate) async fn read_payload_within(
        &self,
        overlay: Option<&Overlay>,
        kind: ObjectKind,
        id: &[u8],
        max: u64,
    ) -> ApiResult<Option<Bytes>> {
        let cached = self.caches.payloads.get(&self.payload_key(kind, id));
        let fits = match cached {
            Some(payload) => payload.len() as u64 <= max,
            None if kind == ObjectKind::Tree && id == self.format().empty_tree_id => true,
            None => {
                let loc = self.locate_any(overlay, kind, id).await?;
                self.frame_header(&loc, kind, id).await?.size <= max
            }
        };
        Ok(match fits {
            true => Some(self.read_payload(overlay, kind, id).await?),
            false => None,
        })
    }

    /// The data of the full frame of a published object as it is stored, in pieces, with its
    /// length.
    pub(crate) async fn stream_stored(
        self: &Arc<Self>,
        loc: ObjLoc,
        kind: ObjectKind,
        id: &[u8],
    ) -> ApiResult<(u64, BoxStream<'static, ApiResult<Bytes>>)> {
        const PIECE: u64 = 1 << 20;
        let header = self.frame_header(&loc, kind, id).await?;
        let start = loc.offset + header.len as u64;
        let end = start + header.data_len;
        let project = self.clone();
        let pieces = futures::stream::try_unfold(start, move |at| {
            let (project, pack) = (project.clone(), loc.pack.clone());
            async move {
                let len = PIECE.min(end - at);
                if len == 0 {
                    return Ok(None);
                }
                let piece = project.read_pack_range(&pack, at, len as u32).await?;
                Ok(Some((piece, at + len)))
            }
        });
        Ok((header.data_len, pieces.boxed()))
    }

    /// The decoded size of a published object, from the header of its frame: nothing is
    /// decompressed.
    pub async fn payload_size(&self, kind: ObjectKind, id: &[u8]) -> ApiResult<u64> {
        let key = self.payload_key(kind, id);
        if let Some(payload) = self.caches.payloads.get(&key) {
            return Ok(payload.len() as u64);
        }
        let loc = self.locate_any(None, kind, id).await?;
        Ok(self.frame_header(&loc, kind, id).await?.size)
    }

    /// At most the first `max` bytes of the payload of a published object, and the size of the
    /// whole payload. A payload over `max` bytes is decoded no further than that, and its frame
    /// is read only as far as needed; it is not cached.
    pub async fn read_payload_head(
        &self,
        kind: ObjectKind,
        id: &[u8],
        max: usize,
    ) -> ApiResult<(Bytes, u64)> {
        /// The first and the largest read of compressed data.
        const FIRST_CHUNK: u64 = 64 << 10;
        const MAX_CHUNK: u64 = 1 << 20;

        let key = self.payload_key(kind, id);
        if let Some(payload) = self.caches.payloads.get(&key) {
            let size = payload.len() as u64;
            return Ok((payload.slice(..payload.len().min(max)), size));
        }
        let loc = self.locate_any(None, kind, id).await?;
        let header = self.frame_header(&loc, kind, id).await?;
        if header.size <= max as u64 {
            return Ok((self.read_payload(None, kind, id).await?, header.size));
        }
        let data_start = loc.offset + header.len as u64;
        let head = match header.encoding {
            Encoding::Raw => {
                self.read_pack_range(&loc.pack, data_start, max as u32)
                    .await?
            }
            Encoding::Zstd => {
                let mut decoder = ZstdHead::new(max).map_err(ApiError::internal)?;
                let (mut offset, mut chunk) = (0, FIRST_CHUNK);
                while offset < header.data_len {
                    job::check()?;
                    let len = chunk.min(header.data_len - offset);
                    let data = self
                        .read_pack_range(&loc.pack, data_start + offset, len as u32)
                        .await?;
                    offset += len;
                    chunk = (chunk * 2).min(MAX_CHUNK);
                    if decoder.feed(&data).map_err(ApiError::internal)? {
                        break;
                    }
                }
                Bytes::from(decoder.into_bytes())
            }
            Encoding::ZstdDelta => unreachable!("frame_header refuses delta frames"),
        };
        if head.len() != max {
            return Err(ApiError::internal(format!(
                "{kind} {} decodes to fewer bytes than its frame declares",
                short_hex(id)
            )));
        }
        self.decoded_bytes
            .fetch_add(head.len() as u64, Ordering::Relaxed);
        Ok((head, header.size))
    }

    /// The payload of an object in pieces, for one too large to hold in memory, and its size. It is
    /// not cached.
    pub(crate) async fn stream_payload(
        self: &Arc<Self>,
        kind: ObjectKind,
        id: &[u8],
    ) -> ApiResult<(u64, BoxStream<'static, ApiResult<Bytes>>)> {
        /// Bytes read, and most bytes decoded, at once.
        const READ: u64 = 1 << 20;
        const PIECE: usize = 256 << 10;

        /// What is left of the frame.
        struct Rest {
            project: Arc<Project>,
            loc: ObjLoc,
            at: u64,
            end: u64,
            /// Read, and not decoded yet.
            data: Bytes,
            decoder: Option<ZstdPieces>,
            /// There can be more of `data` in the decoder.
            more: bool,
            /// Bytes of the payload still to send.
            size: u64,
        }

        impl Rest {
            async fn next(mut self) -> ApiResult<Option<(Bytes, Self)>> {
                while self.size > 0 {
                    if self.data.is_empty() && !self.more {
                        let len = READ.min(self.end - self.at);
                        if len == 0 {
                            break;
                        }
                        let read =
                            self.project
                                .read_pack_range(&self.loc.pack, self.at, len as u32);
                        self.data = read.await?;
                        self.at += len;
                    }
                    let piece = match &mut self.decoder {
                        None => std::mem::take(&mut self.data),
                        Some(decoder) => {
                            let (piece, taken) = decoder
                                .decode(&self.data, PIECE)
                                .map_err(ApiError::internal)?;
                            if taken == 0 && piece.is_empty() && !self.data.is_empty() {
                                break;
                            }
                            self.data = self.data.slice(taken..);
                            self.more = piece.len() >= PIECE;
                            Bytes::from(piece)
                        }
                    };
                    if piece.len() as u64 > self.size {
                        break;
                    }
                    if !piece.is_empty() {
                        self.size -= piece.len() as u64;
                        return Ok(Some((piece, self)));
                    }
                }
                if self.size > 0 {
                    return Err(ApiError::internal(format!(
                        "an object of pack {} has another size than its frame declares",
                        self.loc.pack.id
                    )));
                }
                Ok(None)
            }
        }

        let loc = self.locate_any(None, kind, id).await?;
        let header = self.frame_header(&loc, kind, id).await?;
        let at = loc.offset + header.len as u64;
        let decoder = match header.encoding {
            Encoding::Raw => None,
            Encoding::Zstd => Some(ZstdPieces::new().map_err(ApiError::internal)?),
            Encoding::ZstdDelta => unreachable!("frame_header refuses delta frames"),
        };
        let rest = Rest {
            project: self.clone(),
            at,
            end: at + header.data_len,
            data: Bytes::new(),
            decoder,
            more: false,
            size: header.size,
            loc,
        };
        Ok((
            header.size,
            futures::stream::try_unfold(rest, Rest::next).boxed(),
        ))
    }

    /// The header of the self-contained frame of an object at `loc`, read without its data.
    async fn frame_header(&self, loc: &ObjLoc, kind: ObjectKind, id: &[u8]) -> ApiResult<Header> {
        let len = max_frame_header_len(id.len()).min(loc.len as usize);
        let bytes = self
            .read_pack_range(&loc.pack, loc.offset, len as u32)
            .await?;
        let header = parse_frame_header(&bytes).map_err(ApiError::internal)?;
        if header.kind != kind || header.id != id || header.base.is_some() {
            return Err(ApiError::internal(format!(
                "pack {} has a bad index entry for {kind} {}",
                loc.pack.id,
                short_hex(id)
            )));
        }
        Ok(Header {
            encoding: header.encoding,
            size: header.size,
            data_len: header.data_len,
            len: header.len,
        })
    }

    /// Bytes of object payloads this instance decoded from its packs; cached payloads count
    /// once. Reads of the heads of large objects count only what they decoded.
    pub fn decoded_bytes(&self) -> u64 {
        self.decoded_bytes.load(Ordering::Relaxed)
    }

    /// Reads and decodes the payloads of published objects for a bulk
    /// transfer, in the order of `objects`. Cached payloads are used; the
    /// others are read with [`Project::read_frames`], and are not cached (a transfer would only
    /// evict the working set).
    pub async fn read_payloads(&self, objects: &[ObjKey]) -> ApiResult<Vec<Bytes>> {
        let mut payloads = vec![Bytes::new(); objects.len()];
        let mut missing = Vec::new();
        let mut locs = Vec::new();
        for (i, (kind, id)) in objects.iter().enumerate() {
            if *kind == ObjectKind::Tree && *id == self.format().empty_tree_id {
                continue;
            }
            if let Some(payload) = self
                .caches
                .payloads
                .get(&(self.cache_id(), *kind, id.clone()))
            {
                payloads[i] = payload;
                continue;
            }
            let loc = self
                .locate(*kind, id)
                .ok_or_else(|| object_not_found(*kind, id))?;
            missing.push(i);
            locs.push(loc);
        }
        let frames = self.read_frames(&locs).await?;
        for ((i, loc), frame) in missing.into_iter().zip(&locs).zip(frames) {
            let (kind, id) = &objects[i];
            payloads[i] = self.decode_full_frame(&frame, loc, *kind, id)?;
        }
        Ok(payloads)
    }

    /// Reads the full frames at `locs`, in storage order, with frames close together in a pack
    /// fetched in one read. Gives them in the order of `locs`.
    pub(crate) async fn read_frames(&self, locs: &[ObjLoc]) -> ApiResult<Vec<Bytes>> {
        /// Frames this close are read together, gap included.
        const MAX_GAP: u64 = 64 << 10;
        /// Largest combined read.
        const MAX_RUN: u64 = 8 << 20;

        let mut frames = vec![Bytes::new(); locs.len()];
        let mut reads: Vec<(usize, &ObjLoc)> = locs.iter().enumerate().collect();
        reads.sort_by_key(|(_, loc)| (Arc::as_ptr(&loc.pack), loc.offset));

        let mut start = 0;
        while start < reads.len() {
            let pack = &reads[start].1.pack;
            let run_start = reads[start].1.offset;
            let mut run_end = run_start + u64::from(reads[start].1.len);
            let mut end = start + 1;
            while let Some((_, loc)) = reads.get(end) {
                let loc_end = loc.offset + u64::from(loc.len);
                if !Arc::ptr_eq(&loc.pack, pack)
                    || loc.offset > run_end + MAX_GAP
                    || loc_end - run_start > MAX_RUN
                {
                    break;
                }
                run_end = run_end.max(loc_end);
                end += 1;
            }
            let run = self
                .read_pack_range(pack, run_start, (run_end - run_start) as u32)
                .await?;
            for (i, loc) in &reads[start..end] {
                let at = (loc.offset - run_start) as usize;
                // Without the gaps of the run.
                frames[*i] = Bytes::copy_from_slice(&run[at..at + loc.len as usize]);
            }
            start = end;
        }
        Ok(frames)
    }

    /// Decodes the self-contained frame of an object.
    pub(crate) fn decode_full_frame(
        &self,
        frame_bytes: &[u8],
        loc: &ObjLoc,
        kind: ObjectKind,
        id: &[u8],
    ) -> ApiResult<Bytes> {
        let frame = parse_single_frame(frame_bytes).map_err(ApiError::internal)?;
        if frame.kind != kind || frame.id != id || frame.base.is_some() {
            return Err(ApiError::internal(format!(
                "pack {} has a bad index entry for {kind} {}",
                loc.pack.id,
                short_hex(id)
            )));
        }
        let payload = frame
            .decode(None, self.limits.max_object_size)
            .map_err(ApiError::internal)?;
        self.decoded_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        Ok(Bytes::from(payload))
    }

    pub(crate) async fn read_tree(
        &self,
        overlay: Option<&Overlay>,
        id: &Bytes,
    ) -> ApiResult<Arc<pb::Tree>> {
        if *id == self.format().empty_tree_id {
            return Ok(Arc::new(pb::Tree::default()));
        }
        // The ID can share the bytes of a whole index, which the cache would keep.
        let key = (self.cache_id(), Bytes::copy_from_slice(id));
        if let Some(tree) = self.caches.trees.get(&key) {
            return Ok(tree);
        }
        let payload = self.read_payload(overlay, ObjectKind::Tree, id).await?;
        // A walk reads thousands of trees, which all may come from the cache: let others run.
        match payload.len() > LARGE_TREE {
            true => tokio::task::yield_now().await,
            false => tokio::task::consume_budget().await,
        }
        let tree = shelter_proto::git::decode_tree(&payload, self.id_len()).map_err(|err| {
            ApiError::internal(format!(
                "stored tree {} is malformed: {err}",
                hex::encode(id)
            ))
        })?;
        let tree = Arc::new(tree);
        let entry = |entry: &pb::TreeEntry| size_of::<pb::TreeEntry>() + 64 + entry.name.len();
        let size = tree.entries.iter().map(entry).sum();
        self.caches.trees.insert_sized(key, tree.clone(), size);
        Ok(tree)
    }
}

fn missing_pack(pack_id: &str) -> ApiError {
    ApiError::internal(format!("pack {pack_id} is missing"))
}

fn object_not_found(kind: ObjectKind, id: &[u8]) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "object_not_found",
        format!("{kind} {} not found", hex::encode(id)),
    )
}

/// `op` in memory of its own. The IDs of a pushed one share the bytes of the request that named them,
/// with its inline pack, and each ref would keep those of the push that wrote it.
fn compact_op(op: pb::StoredOperation) -> pb::StoredOperation {
    pb::StoredOperation::decode(&op.encode_to_vec()[..]).expect("an encoded message decodes")
}

fn projects_busy() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        error_code::PROJECTS_BUSY,
        "too many large projects are in use; try again soon",
    )
}

/// Applies the pin deltas of `op` to `pins`, as `Storage` applies them to `shelter_pins`.
fn apply_pins(pins: &mut BTreeSet<Bytes>, op: &pb::StoredOperation) {
    for id in &op.removed_pins {
        pins.remove(id);
    }
    // An ID can share the bytes of a whole request ([`compact_op`]).
    pins.extend(op.added_pins.iter().map(|id| Bytes::copy_from_slice(id)));
}

/// Validates the bookmark that clones check out; `""` means `main`. A name reserved for
/// proposals (`pr-N`, `pr-N/…`) is refused: no push could create that bookmark.
fn validate_default_bookmark(name: String) -> ApiResult<String> {
    let name = if name.is_empty() {
        "main".to_owned()
    } else {
        name
    };
    if !shelter_proto::http::is_valid_ref_name(&name) {
        return Err(ApiError::bad_request(
            "bad_ref_name",
            format!("invalid default bookmark {name:?}"),
        ));
    }
    if shelter_proto::refs::is_reserved_bookmark_name(&name) {
        return Err(ApiError::bad_request(
            "bad_ref_name",
            format!("default bookmark {name:?} is reserved for proposal refs"),
        ));
    }
    if shelter_proto::refs::is_commit_id_name(&name) {
        return Err(ApiError::bad_request(
            "bad_ref_name",
            format!("default bookmark {name:?} looks like a commit ID"),
        ));
    }
    Ok(name)
}

/// Most bytes of the description of a project, as in the forms. The home page shows them all.
const MAX_DESCRIPTION: usize = 2_048;

fn validate_description(description: &str) -> ApiResult<()> {
    if description.len() <= MAX_DESCRIPTION {
        return Ok(());
    }
    Err(ApiError::bad_request(
        "bad_description",
        format!("a project's description has at most {MAX_DESCRIPTION} bytes"),
    ))
}

fn project_info(key: &ProjectPath, config: &pb::ProjectConfig, op_seq: u64) -> pb::ProjectInfo {
    pb::ProjectInfo {
        path: key.to_string(),
        project_id: config.project_id.clone(),
        object_format: config.object_format.clone(),
        default_bookmark: config.default_bookmark.clone(),
        description: config.description.clone(),
        created_at_millis: config.created_at_millis,
        op_seq,
        subprojects: Vec::new(),
    }
}

/// [`ObjectSource`] over a project's published objects plus an optional
/// overlay of unpublished packs.
pub struct ProjectSource<'a> {
    pub project: &'a Project,
    pub overlay: Option<&'a Overlay>,
}

#[async_trait]
impl ObjectSource for ProjectSource<'_> {
    async fn commit(&self, id: &Bytes) -> Result<Arc<pb::Commit>, WalkError> {
        if let Some(commit) = self.project.with_graph(|graph| graph.commit(id).cloned()) {
            return Ok(commit);
        }
        self.overlay
            .and_then(|overlay| overlay.commits.get(id).cloned())
            .ok_or_else(|| WalkError::not_found(ObjectKind::Commit, id))
    }

    async fn tree(&self, id: &Bytes) -> Result<Arc<pb::Tree>, WalkError> {
        if !self
            .project
            .has_object_in(self.overlay, ObjectKind::Tree, id)
        {
            return Err(WalkError::not_found(ObjectKind::Tree, id));
        }
        self.project
            .read_tree(self.overlay, id)
            .await
            .map_err(WalkError::other)
    }

    /// Published commits have all their objects, so only an overlay is looked up.
    fn has_blob(&self, kind: ObjectKind, id: &Bytes) -> bool {
        self.overlay.is_none() || self.project.has_object_in(self.overlay, kind, id)
    }
}

/// All projects known to this server process.
pub struct Registry {
    storage: Arc<Storage>,
    limits: Arc<Limits>,
    caches: Arc<Caches>,
    /// The loaded projects. Whoever creates, edits, moves or deletes a project holds the lock until its
    /// rows are written, so nothing slow may run under it, such as a load.
    projects: Arc<tokio::sync::Mutex<Loaded>>,
    /// The turns to load a project ([`Registry::get`]).
    loads: Mutex<HashMap<ProjectPath, Weak<tokio::sync::Mutex<()>>>>,
}

type Loaded = HashMap<ProjectPath, Arc<Project>>;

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
            loads: Mutex::default(),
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

    /// The project at `key`. A loaded one that storage has replaced by another project is dropped:
    /// another server process deleted or moved it, and created the project that has the path now.
    ///
    /// Only those who want the same project wait for its load, which goes on if they leave.
    pub async fn get(&self, key: &ProjectPath) -> ApiResult<Arc<Project>> {
        let (id, _) = self.stored(key, Ok(None)).await?;
        if let Some(project) = self.loaded_at(key, id).await {
            return Ok(project);
        }
        let turn = self.load_turn(key).lock_owned().await;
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

    /// The lock of whoever loads the project at `key`.
    fn load_turn(&self, key: &ProjectPath) -> Arc<tokio::sync::Mutex<()>> {
        let mut loads = self.loads.lock();
        if let Some(turn) = loads.get(key).and_then(Weak::upgrade) {
            return turn;
        }
        loads.retain(|_, turn| turn.strong_count() > 0);
        let turn = Arc::default();
        loads.insert(key.clone(), Arc::downgrade(&turn));
        turn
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
            // One from before the limit can stay.
            if description != config.description {
                validate_description(&description)?;
                edited = true;
                config.description = description;
            }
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
    pub fn spawn_janitor(self: &Arc<Self>, background: &Background, idle: std::time::Duration) {
        let registry = self.clone();
        background.every(std::time::Duration::from_secs(60), move || {
            let registry = registry.clone();
            async move { registry.clean(idle).await }
        });
    }

    /// One pass of [`Registry::spawn_janitor`].
    pub(crate) async fn clean(&self, idle: std::time::Duration) {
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
