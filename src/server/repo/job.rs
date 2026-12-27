//! Jobs: the units of jj work.
//!
//! jj's store runs backend futures to completion on the calling thread, so jj work runs on
//! blocking threads, one job at a time per thread. [`run`] gives each job:
//!
//! * permits of two semaphores, one for the process ([`Limits::jj_jobs`]) and one for the
//!   project ([`Limits::jj_project_jobs`]), so jj work never fills the blocking pool that other
//!   reads (`tokio::fs`) need;
//! * a deadline and a cancel flag that [`check`] tests: every `ShelterBackend` read and every
//!   revset row checks it, so a timed-out or abandoned job stops at its next read. The call
//!   settles only once the job has stopped;
//! * a scratch [`Session`] for the objects jj writes, freed when the job ends, within one budget
//!   for the process ([`Limits::jj_scratch_bytes`]);
//! * a cache of commit signatures that the job prefetched in batches (see
//!   [`prefetch_signatures`]);
//! * while [`sign_with`] is in effect, the key that signs the commits jj writes;
//! * the tracing span of the caller;
//! * stack for the merges of the project's history, over which jj recurses;
//! * a count of what jj reads for one merge or diff ([`count_reads`]), so that it never holds more
//!   in memory than [`Limits`](crate::server::project::Limits) allow, neither one job nor all
//!   together.
//!
//! The job is reachable from the backend through a thread-local ([`current`]).
//!
//! [`Limits::jj_jobs`]: crate::server::project::Limits::jj_jobs
//! [`Limits::jj_project_jobs`]: crate::server::project::Limits::jj_project_jobs
//! [`Limits::jj_scratch_bytes`]: crate::server::project::Limits::jj_scratch_bytes

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use jj_lib::backend::BackendError;
use jj_lib::backend::BackendResult;
use jj_lib::backend::SecureSig;
use jj_lib::repo_path::RepoPath;
use jj_lib::repo_path::RepoPathBuf;
use parking_lot::Condvar;
use parking_lot::Mutex;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use treat::axum::http::StatusCode;

use crate::server::error;
use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Limits;
use crate::server::project::Project;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::lines;
use crate::server::repo::merges::NewCommits;
use crate::server::repo::merges::TooComplex;
use crate::server::server_signing::ServerSigner;
use crate::server::storage::ProjectId;
use crate::server::visitors;

/// The stack of a job: that of a blocking thread, as Tokio makes them by default.
const STACK: usize = 2 << 20;

/// Stack per level of jj's recursion over merges (`find_recursive_merge_commits`), which takes under
/// 1.8 KiB in a debug build.
const STACK_PER_MERGE: usize = 4 << 10;

/// The levels of that recursion that fit in [`STACK`], with room for the rest of a job.
const MERGES_ON_STACK: u32 = 256;

/// Commits whose signatures are read in one batch.
const SIGNATURE_BATCH: usize = 512;

/// The job was cancelled, or ran past its deadline.
#[derive(Debug, thiserror::Error)]
#[error("the jj work was cancelled or timed out")]
pub struct Cancelled;

/// Why a job did not finish.
#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error("the jj work timed out")]
    TimedOut,
    #[error("the jj work failed: {0}")]
    Failed(String),
    /// What [`fail`] was given.
    #[error("{0:?}")]
    Read(ApiError),
}

/// The code of [`Busy`].
pub const MERGES_BUSY: &str = "merges_busy";

/// Other jobs hold the memory this one needs ([`LargeMerges`], [`ScratchBudget`]). Unlike
/// [`TooComplex`], that passes, so nothing may keep it as the answer.
#[derive(Debug, thiserror::Error)]
#[error("the server is busy with other large merges and diffs; try again in a moment")]
pub struct Busy(());

impl Busy {
    /// Also keeps the pages that render now out of the page cache: some reads show less instead
    /// of failing, and the job doesn't know its page.
    pub fn new() -> Self {
        error::count_server_error();
        Self(())
    }
}

impl From<Busy> for ApiError {
    fn from(err: Busy) -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            MERGES_BUSY,
            err.to_string(),
        )
    }
}

impl From<JobError> for ApiError {
    fn from(err: JobError) -> Self {
        match err {
            JobError::TimedOut => {
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "timeout", err.to_string())
            }
            JobError::Failed(_) => ApiError::internal(err),
            JobError::Read(err) => err,
        }
    }
}

/// The byte budget of all scratch sessions of the process.
pub struct ScratchBudget {
    limit: usize,
    used: AtomicUsize,
}

impl ScratchBudget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: AtomicUsize::new(0),
        }
    }

    /// Bytes held by live sessions.
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, bytes: usize) -> Result<(), String> {
        let mut used = self.used.load(Ordering::Relaxed);
        loop {
            let Some(total) = used.checked_add(bytes).filter(|total| *total <= self.limit) else {
                return Err(format!(
                    "writing {bytes} bytes would exceed the scratch budget ({used} of {} bytes \
                     in use)",
                    self.limit
                ));
            };
            match self
                .used
                .compare_exchange_weak(used, total, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(actual) => used = actual,
            }
        }
    }

    pub fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// The objects jj wrote during one job, by Git object type and ID. Blobs are kept as
/// [`ObjectKind::File`] whether jj wrote them as files or symlinks, like Git keeps one blob.
pub struct Session {
    budget: Arc<ScratchBudget>,
    /// The part of `budget` that visitors have, for one of them.
    visitors: Option<Arc<ScratchBudget>>,
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    objects: HashMap<(ObjectKind, Bytes), Bytes>,
    /// Payload bytes of `objects`, reserved from the budget.
    bytes: usize,
}

impl Session {
    fn new(budget: Arc<ScratchBudget>, visitors: Option<Arc<ScratchBudget>>) -> Self {
        Self {
            budget,
            visitors,
            kept: Mutex::default(),
        }
    }

    fn reserve(&self, bytes: usize) -> Result<(), String> {
        let Some(visitors) = &self.visitors else {
            return self.budget.reserve(bytes);
        };
        visitors.reserve(bytes)?;
        (self.budget.reserve(bytes)).inspect_err(|_| visitors.release(bytes))
    }

    fn key(kind: ObjectKind, id: &[u8]) -> (ObjectKind, Bytes) {
        let kind = match kind {
            ObjectKind::Symlink => ObjectKind::File,
            kind => kind,
        };
        (kind, Bytes::copy_from_slice(id))
    }

    pub fn get(&self, kind: ObjectKind, id: &[u8]) -> Option<Bytes> {
        self.kept.lock().objects.get(&Self::key(kind, id)).cloned()
    }

    /// Keeps an object. A write that exceeds the remaining budget fails; nothing is evicted, so
    /// every object written in a job stays readable until the job ends. A job that needs more than all of
    /// the budget does too much; one that finds it used by others may try again.
    pub fn insert(&self, kind: ObjectKind, id: &[u8], payload: Bytes) -> BackendResult<()> {
        let mut kept = self.kept.lock();
        let key = Self::key(kind, id);
        if kept.objects.contains_key(&key) {
            return Ok(());
        }
        if let Err(err) = self.reserve(payload.len()) {
            if kept.bytes + payload.len() > self.budget.limit {
                return Err(TooComplex::Bytes.into());
            }
            tracing::warn!("{err}");
            return Err(BackendError::Other(Busy::new().into()));
        }
        kept.bytes += payload.len();
        kept.objects.insert(key, payload);
        Ok(())
    }

    /// Every object kept so far, as `(kind, id, payload)`; blobs are [`ObjectKind::File`]. A job
    /// whose writes outlive it (a server merge) packs these before its session ends.
    pub fn objects(&self) -> Vec<(ObjectKind, Bytes, Bytes)> {
        self.kept
            .lock()
            .objects
            .iter()
            .map(|((kind, id), payload)| (*kind, id.clone(), payload.clone()))
            .collect()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let bytes = self.kept.get_mut().bytes;
        self.budget.release(bytes);
        if let Some(visitors) = &self.visitors {
            visitors.release(bytes);
        }
    }
}

/// The merges and diffs that may hold much memory at once ([`Limits::large_merges`]).
pub struct LargeMerges {
    count: usize,
    running: Mutex<Vec<LargeMerge>>,
    freed: Condvar,
}

/// Whose large merge or diff runs or waits.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct LargeMerge {
    pub project: ProjectId,
    /// It is of a visitor without an account ([`visitors::reading`]).
    pub visitor: bool,
}

impl LargeMerges {
    pub fn new(count: usize) -> Self {
        Self {
            count,
            running: Mutex::default(),
            freed: Condvar::new(),
        }
    }

    /// Blocks the thread until one is free for `asked`, or the caller has to `give_up`. The last
    /// one is for other projects, and visitors leave one more to users, in all and in each project.
    pub fn take(&self, asked: LargeMerge, give_up: impl Fn() -> bool) -> Result<(), Busy> {
        let most = self.count.saturating_sub(1).max(1);
        let of_visitors = most.saturating_sub(1).max(1);
        let is_full = |running: &[LargeMerge]| {
            let of = |visitor: bool, project: Option<ProjectId>| {
                let counts = |of: &&LargeMerge| {
                    (of.visitor || !visitor) && project.is_none_or(|id| id == of.project)
                };
                running.iter().filter(counts).count()
            };
            let project = Some(asked.project);
            running.len() >= self.count
                || of(false, project) >= most
                || asked.visitor && (of(true, None) >= most || of(true, project) >= of_visitors)
        };
        let mut running = self.running.lock();
        while is_full(&running) {
            if give_up() {
                return Err(Busy::new());
            }
            self.freed
                .wait_for(&mut running, Duration::from_millis(100));
        }
        running.push(asked);
        Ok(())
    }

    pub fn give_back(&self, taken: LargeMerge) {
        let mut running = self.running.lock();
        if let Some(at) = running.iter().position(|of| *of == taken) {
            running.swap_remove(at);
        }
        self.freed.notify_all();
    }
}

/// What the bytes that jj reads are for, which decides how long it holds them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reads {
    /// A merge of trees: everything read may stay until it is done.
    Merge,
    /// A diff of two trees, or a look at one: each path goes when the next one comes.
    Diff,
}

/// The bytes read for the current merge or diff.
struct Counted {
    reads: Reads,
    paths: HashMap<RepoPathBuf, PathReads>,
    total: u64,
    /// Memory of the folders.
    folders: u64,
}

impl Counted {
    fn of(&mut self, path: &RepoPath) -> &mut PathReads {
        if !self.paths.contains_key(path) {
            self.paths.insert(path.to_owned(), PathReads::default());
        }
        self.paths.get_mut(path).expect("inserted above")
    }
}

/// What a merge or diff read for one path.
#[derive(Default)]
struct PathReads {
    bytes: u64,
    /// The files asked for so far.
    files: usize,
    /// The first base of a merge of files, once it is read, and before that the versions to
    /// compare with it.
    base: Option<Bytes>,
    early: Vec<Bytes>,
    work: lines::Work,
}

impl PathReads {
    /// Counts what jj does with version `n` of a merge: it compares each with the first base, which
    /// comes second.
    fn version(&mut self, limits: &Limits, n: usize, text: Bytes) -> Result<(), TooComplex> {
        match &self.base {
            Some(base) => self.work.compare(limits, base, &text),
            None if n == 1 => {
                for early in std::mem::take(&mut self.early) {
                    self.work.compare(limits, &text, &early)?;
                }
                self.base = Some(text);
                Ok(())
            }
            None => {
                self.early.push(text);
                Ok(())
            }
        }
    }
}

/// The context of the job running on this thread.
pub struct Job {
    limits: Arc<Limits>,
    /// Whose it is, in case it has a large merge.
    of: LargeMerge,
    counted: Mutex<Option<Counted>>,
    large_merges: Arc<LargeMerges>,
    /// Whether the current merge or diff is one of `large_merges`.
    large: AtomicBool,
    timeout: Option<Duration>,
    deadline: Option<Instant>,
    cancelled: Arc<AtomicBool>,
    /// The error that ends the job ([`fail`]).
    failed: Mutex<Option<JobError>>,
    scratch: Session,
    signatures: Mutex<HashMap<Bytes, Option<SecureSig>>>,
    signer: Mutex<Option<Arc<ServerSigner>>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.forget_large();
    }
}

impl Job {
    /// Fails once the job was cancelled or ran past its deadline.
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.stopped() {
            return Err(Cancelled);
        }
        Ok(())
    }

    fn stopped(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
    }

    pub fn scratch(&self) -> &Session {
        &self.scratch
    }

    /// The signature of a commit, if this job prefetched it.
    pub fn signature(&self, id: &[u8]) -> Option<Option<SecureSig>> {
        self.signatures.lock().get(id).cloned()
    }

    /// The key that signs a commit written now, if any.
    pub fn signer(&self) -> Option<Arc<ServerSigner>> {
        self.signer.lock().clone()
    }

    /// Counts `bytes` that jj is about to read for `path`, if the job counts ([`count_reads`]).
    /// Waits while too many others hold as much. That blocks the thread, which is the job's own: jj
    /// has several reads in progress, and doesn't always go on with the one that would be next.
    pub fn read(&self, path: &RepoPath, bytes: u64) -> BackendResult<()> {
        let held = {
            let mut counted = self.counted.lock();
            let Some(counted) = &mut *counted else {
                return Ok(());
            };
            counted.total = counted.total.saturating_add(bytes);
            let of_path = &mut counted.of(path).bytes;
            *of_path = of_path.saturating_add(bytes);
            let of_path = *of_path;
            let held = match counted.reads {
                Reads::Merge => counted.total,
                Reads::Diff => of_path,
            };
            if of_path > self.limits.max_merge_path_bytes || held > self.limits.max_merge_bytes {
                return Err(TooComplex::Bytes.into());
            }
            held
        };
        self.hold(held)
    }

    /// Counts a folder that jj is about to read, which takes `bytes` of memory. A merge or diff
    /// holds all of its folders. Other work goes through one after another.
    pub fn read_folder(&self, bytes: u64) -> BackendResult<()> {
        let held = match &mut *self.counted.lock() {
            Some(counted) => {
                counted.folders += bytes;
                counted.folders
            }
            None => bytes,
        };
        if held > self.limits.max_merge_bytes {
            return Err(TooComplex::Bytes.into());
        }
        self.hold(held)
    }

    /// Waits for a permit if the current merge or diff holds `held` bytes and that is much.
    fn hold(&self, held: u64) -> BackendResult<()> {
        if held > self.limits.large_merge_bytes && !self.large.load(Ordering::Relaxed) {
            // The rest of the time is for the work, and for saying that there was no room.
            let until = self.timeout.map(|timeout| Instant::now() + timeout / 2);
            let last = self
                .timeout
                .zip(self.deadline)
                .map(|(timeout, end)| end - timeout / 10);
            let give_up = || {
                let now = Instant::now();
                self.stopped()
                    || until.is_some_and(|at| now >= at)
                    || last.is_some_and(|at| now >= at)
            };
            (self.large_merges.take(self.of, give_up))
                .map_err(|err| BackendError::Other(err.into()))?;
            self.large.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    fn forget_large(&self) {
        if self.large.swap(false, Ordering::Relaxed) {
            self.large_merges.give_back(self.of);
        }
    }

    /// The number of the file that jj asks for next at `path`, if it is for a merge: jj asks for all
    /// versions in order.
    pub fn next_version(&self, path: &RepoPath) -> Option<usize> {
        let mut counted = self.counted.lock();
        let counted = (counted.as_mut()).filter(|counted| counted.reads == Reads::Merge)?;
        let of_path = counted.of(path);
        of_path.files += 1;
        Some(of_path.files - 1)
    }

    /// Counts what comparing the lines of version `n` of `path` takes.
    pub fn version(&self, path: &RepoPath, n: usize, text: Bytes) -> BackendResult<()> {
        match &mut *self.counted.lock() {
            Some(counted) => Ok(counted.of(path).version(&self.limits, n, text)?),
            None => Ok(()),
        }
    }

    /// Forgets the prefetched signatures.
    pub fn clear_signatures(&self) {
        self.signatures.lock().clear();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Job>>> = const { RefCell::new(None) };
    /// The commits the job wrote, as far as [`merges`](crate::server::repo::merges) met them.
    static NEW_COMMITS: Rc<RefCell<NewCommits>> = Rc::default();
    /// What the merges of the job walked of the history.
    static MERGE_STEPS: Cell<usize> = const { Cell::new(0) };
}

/// Counts from here on what jj reads for the next merge or diff of the job on this thread, apart
/// from the one before.
pub fn count_reads(reads: Reads) {
    let Some(job) = current() else {
        return;
    };
    *job.counted.lock() = Some(Counted {
        reads,
        paths: HashMap::new(),
        total: 0,
        folders: 0,
    });
    job.forget_large();
}

/// What the current merge or diff of the job on this thread read so far: the most for one path, all
/// together, and the most steps of comparing lines.
#[cfg(test)]
pub fn counted() -> (u64, u64, u64) {
    let job = current().expect("a job");
    let counted = job.counted.lock();
    let counted = counted.as_ref().expect("a job that counts");
    let most = |of: fn(&PathReads) -> u64| counted.paths.values().map(of).max().unwrap_or(0);
    (
        most(|path| path.bytes),
        counted.total,
        most(|path| path.work.steps()),
    )
}

/// Ends the counting of [`count_reads`], for jj work that reads one version after another.
pub fn stop_counting() {
    if let Some(job) = current() {
        *job.counted.lock() = None;
    }
}

/// The new commits of the job on this thread.
pub(super) fn new_commits() -> Rc<RefCell<NewCommits>> {
    NEW_COMMITS.with(Rc::clone)
}

/// How many steps the merges of the job on this thread took.
pub fn merge_steps() -> usize {
    MERGE_STEPS.get()
}

pub(super) fn add_merge_steps(steps: usize) {
    MERGE_STEPS.set(MERGE_STEPS.get() + steps);
}

/// The job running on this thread, if any.
pub fn current() -> Option<Arc<Job>> {
    CURRENT.with(|current| current.borrow().clone())
}

/// Fails once the job running on this thread was cancelled or ran past its deadline. Work
/// outside a job never stops.
pub fn check() -> Result<(), Cancelled> {
    current().map_or(Ok(()), |job| job.check())
}

/// Waits until the job on this thread may hold `bytes` to compare lines. If there is no room, the
/// job ends.
pub(super) fn hold(bytes: u64) -> Result<(), TooComplex> {
    let Some(job) = current() else {
        return Ok(());
    };
    job.hold(bytes).map_err(|err| {
        fail(backend_err(err));
        TooComplex::Bytes
    })
}

/// Ends the job on this thread with `err`, for code that jj calls and that can't answer with an
/// error. Whatever the job answers is dropped, and it stops at its next [`check`].
pub fn fail(err: ApiError) {
    let job = current().expect("filters run in jobs");
    let err = match job.stopped() {
        true => JobError::TimedOut,
        false => JobError::Read(err),
    };
    job.failed.lock().get_or_insert(err);
    job.cancelled.store(true, Ordering::Relaxed);
}

/// Ends [`sign_with`] when it is dropped.
pub struct Signing(Arc<Job>);

impl Drop for Signing {
    fn drop(&mut self) {
        *self.0.signer.lock() = None;
    }
}

/// Signs the commits that the job running on this thread writes with `signer`, until the result
/// is dropped. `None` outside a job, where jj can't write commits.
///
/// jj can only sign with its own signing backends, and a signature is part of the commit ID that
/// the next commit names as its parent, so
/// [`ShelterBackend`](crate::server::repo::backend::ShelterBackend) signs each commit as it
/// writes it.
pub fn sign_with(signer: &Arc<ServerSigner>) -> Option<Signing> {
    let job = current()?;
    *job.signer.lock() = Some(signer.clone());
    Some(Signing(job))
}

/// Sets the job of this thread until it is dropped.
struct Enter;

impl Enter {
    fn new(job: Arc<Job>) -> Self {
        CURRENT.with(|current| *current.borrow_mut() = Some(job));
        NEW_COMMITS.with(|new| *new.borrow_mut() = NewCommits::default());
        MERGE_STEPS.set(0);
        Self
    }
}

impl Drop for Enter {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = None);
        NEW_COMMITS.with(|new| *new.borrow_mut() = NewCommits::default());
    }
}

/// Sets the cancel flag when the caller stops waiting.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Runs `work` with stack for a history with `merges` merges on one way: on this thread, or on one
/// of its own while this one waits. Fails if the system has no memory for the stack.
fn with_stack<T: Send>(merges: u32, work: impl FnOnce() -> T + Send) -> std::io::Result<T> {
    if merges <= MERGES_ON_STACK {
        return Ok(work());
    }
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        let thread = std::thread::Builder::new()
            .name("jj-job".into())
            .stack_size(STACK + merges as usize * STACK_PER_MERGE)
            .spawn_scoped(scope, || {
                let _runtime = runtime.enter();
                work()
            })?;
        match thread.join() {
            Ok(done) => Ok(done),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    })
}

/// Runs `body` as a job of `project` on a blocking thread. With a `timeout`, the job is
/// cancelled when it runs out, and the call fails with [`JobError::TimedOut`] once the job has
/// stopped. A job that fails after its deadline counts as timed out too. A caller that stops
/// waiting cancels the job; its permits stay taken until it stops.
pub async fn run<T, E>(
    project: &Project,
    timeout: Option<Duration>,
    body: impl FnOnce() -> Result<T, E> + Send + 'static,
) -> Result<T, E>
where
    T: Send + 'static,
    E: From<JobError> + Send + 'static,
{
    let closed = |_| E::from(JobError::Failed("the jj job limits were closed".into()));
    // In this order, the jobs of one project that wait for each other hold nothing that others need.
    let local = project.jj.jobs().acquire_owned().await.map_err(closed)?;
    let process = project
        .caches()
        .jj_jobs
        .clone()
        .acquire_owned()
        .await
        .map_err(closed)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let caches = project.caches();
    let visitor = visitors::reading();
    let job = Arc::new(Job {
        limits: project.limits.clone(),
        of: LargeMerge {
            project: project.id,
            visitor,
        },
        counted: Mutex::new(None),
        large_merges: caches.large_merges.clone(),
        large: AtomicBool::new(false),
        timeout,
        deadline: timeout.map(|timeout| Instant::now() + timeout),
        cancelled: cancelled.clone(),
        failed: Mutex::new(None),
        scratch: Session::new(
            caches.scratch.clone(),
            visitor.then(|| caches.visitor_scratch.clone()),
        ),
        signatures: Mutex::new(HashMap::new()),
        signer: Mutex::new(None),
    });
    let span = tracing::Span::current();
    let running = job.clone();
    // A merge that recurses deeper has too many terms, and never gets to jj.
    let deepest = u32::try_from(project.limits().max_merge_terms / 2).unwrap_or(u32::MAX);
    let merges = project.with_graph(|graph| graph.merge_depth().min(deepest));
    let mut handle = tokio::task::spawn_blocking(move || {
        let _permits = (process, local);
        let work = || {
            span.in_scope(|| {
                let _enter = Enter::new(running);
                body()
            })
        };
        with_stack(merges, work).unwrap_or_else(|err| {
            let message = format!("no stack for a history of {merges} merges: {err}");
            Err(JobError::Failed(message).into())
        })
    });
    let cancel = CancelOnDrop(cancelled.clone());
    let joined = match timeout {
        None => (&mut handle).await,
        Some(timeout) => match tokio::time::timeout(timeout, &mut handle).await {
            Ok(joined) => joined,
            Err(_) => {
                cancelled.store(true, Ordering::Relaxed);
                let _ = handle.await;
                return Err(JobError::TimedOut.into());
            }
        },
    };
    // The job has ended: whether it was stopped is settled before the guard sets the flag.
    let stopped = job.stopped();
    drop(cancel);
    if let (Ok(_), Some(err)) = (&joined, job.failed.lock().take()) {
        return Err(err.into());
    }
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) if stopped => Err(JobError::TimedOut.into()),
        Ok(Err(err)) => Err(err),
        Err(err) => Err(JobError::Failed(err.to_string()).into()),
    }
}

/// Reads the signatures of signed commits into the current job, in batches of nearby reads.
/// Commits that are not signed, or that the job already has, are skipped.
pub async fn prefetch_signatures(project: &Project, ids: &[Bytes]) -> ApiResult<()> {
    let Some(job) = current() else {
        return Ok(());
    };
    let missing: Vec<Bytes> = project.with_graph(|graph| {
        ids.iter()
            .filter(|id| graph.commit(id).is_some_and(|commit| commit.signed))
            .filter(|id| !job.signatures.lock().contains_key(*id))
            .cloned()
            .collect()
    });
    for batch in missing.chunks(SIGNATURE_BATCH) {
        job.check()?;
        let objects: Vec<_> = batch
            .iter()
            .map(|id| (ObjectKind::Commit, id.clone()))
            .collect();
        let payloads = project.read_payloads(&objects).await?;
        let mut signatures = job.signatures.lock();
        for (id, payload) in batch.iter().zip(payloads) {
            let signature = git::commit_signature(&payload)
                .map_err(ApiError::internal)?
                .map(|(data, sig)| SecureSig { data, sig });
            signatures.insert(id.clone(), signature);
        }
    }
    Ok(())
}
