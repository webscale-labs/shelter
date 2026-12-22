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
//! * stack for the merges of the project's history, over which jj recurses.
//!
//! The job is reachable from the backend through a thread-local ([`current`]).
//!
//! [`Limits::jj_jobs`]: crate::server::project::Limits::jj_jobs
//! [`Limits::jj_project_jobs`]: crate::server::project::Limits::jj_project_jobs
//! [`Limits::jj_scratch_bytes`]: crate::server::project::Limits::jj_scratch_bytes

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use jj_lib::backend::SecureSig;
use parking_lot::Mutex;
use shelter_proto::ObjectKind;
use shelter_proto::git;
use treat::axum::http::StatusCode;

use crate::server::error::ApiError;
use crate::server::error::ApiResult;
use crate::server::project::Project;
use crate::server::server_signing::ServerSigner;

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
}

impl From<JobError> for ApiError {
    fn from(err: JobError) -> Self {
        match err {
            JobError::TimedOut => {
                ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "timeout", err.to_string())
            }
            JobError::Failed(_) => ApiError::internal(err),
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

    fn reserve(&self, bytes: usize) -> Result<(), String> {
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

    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

/// The objects jj wrote during one job, by Git object type and ID. Blobs are kept as
/// [`ObjectKind::File`] whether jj wrote them as files or symlinks, like Git keeps one blob.
pub struct Session {
    budget: Arc<ScratchBudget>,
    kept: Mutex<Kept>,
}

#[derive(Default)]
struct Kept {
    objects: HashMap<(ObjectKind, Bytes), Bytes>,
    /// Payload bytes of `objects`, reserved from the budget.
    bytes: usize,
}

impl Session {
    fn new(budget: Arc<ScratchBudget>) -> Self {
        Self {
            budget,
            kept: Mutex::default(),
        }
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
    /// every object written in a job stays readable until the job ends.
    pub fn insert(&self, kind: ObjectKind, id: &[u8], payload: Bytes) -> Result<(), String> {
        let mut kept = self.kept.lock();
        let key = Self::key(kind, id);
        if kept.objects.contains_key(&key) {
            return Ok(());
        }
        self.budget.reserve(payload.len())?;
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
        self.budget.release(self.kept.get_mut().bytes);
    }
}

/// The context of the job running on this thread.
pub struct Job {
    deadline: Option<Instant>,
    cancelled: Arc<AtomicBool>,
    scratch: Session,
    signatures: Mutex<HashMap<Bytes, Option<SecureSig>>>,
    signer: Mutex<Option<Arc<ServerSigner>>>,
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

    /// Forgets the prefetched signatures.
    pub fn clear_signatures(&self) {
        self.signatures.lock().clear();
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Job>>> = const { RefCell::new(None) };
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
        Self
    }
}

impl Drop for Enter {
    fn drop(&mut self) {
        CURRENT.with(|current| *current.borrow_mut() = None);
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
    let process = project
        .caches()
        .jj_jobs
        .clone()
        .acquire_owned()
        .await
        .map_err(closed)?;
    let local = project.jj.jobs().acquire_owned().await.map_err(closed)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let job = Arc::new(Job {
        deadline: timeout.map(|timeout| Instant::now() + timeout),
        cancelled: cancelled.clone(),
        scratch: Session::new(project.caches().scratch.clone()),
        signatures: Mutex::new(HashMap::new()),
        signer: Mutex::new(None),
    });
    let span = tracing::Span::current();
    let running = job.clone();
    let merges = project.with_graph(|graph| graph.merge_depth());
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
