//! The limits of uploads and packs, which take much time and memory: decoding what was uploaded,
//! checking what is pushed, and building packs for Git clients.
//!
//! | Limit | Holds | For |
//! | --- | --- | --- |
//! | [`Limits::user_uploads`] | a request of one user that names packs or has one: an upload, a push, a proposal, a scratch run | the request; from before its body for uploads and pushes |
//! | [`Limits::user_fetches`] | a fetch of one user that is planned for this client alone, also with Git | from the plan to the end of its response |
//! | as many again | a large body of a fetch of one user | until the fetch has the place above |
//! | [`Limits::clone_builds`] | a clone snapshot that is being built | the build |
//! | as many again | the check of the packs of one user | the check, which outlives the request |
//! | [`Limits::ingest_jobs`] | the decoding of a pack, or the check of a push | turns of [`TURN`] |
//! | [`STARTED`] times as many | the same, as they keep their memory between turns | the job |
//! | half of those | what runs for more than [`LONG`] | the rest of the job |
//! | [`Limits::pack_jobs`] | some objects of a pack for Git | the job, not the wait for the client |
//! | [`Limits::max_index`] | the memory of the indexes of unpublished packs over [`LARGE_UPLOAD`], together | the request, or its check |
//! | a quarter of it | the same for smaller ones | the same |
//!
//! [`run`] does the work on a blocking thread, so that it never keeps other requests waiting. Long
//! work goes on in turns, so a large push doesn't hold up small ones.
//!
//! [`Limits::user_uploads`]: crate::server::project::Limits::user_uploads
//! [`Limits::user_fetches`]: crate::server::project::Limits::user_fetches
//! [`Limits::clone_builds`]: crate::server::project::Limits::clone_builds
//! [`Limits::ingest_jobs`]: crate::server::project::Limits::ingest_jobs
//! [`Limits::pack_jobs`]: crate::server::project::Limits::pack_jobs

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Weak};
use std::task::Poll;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use shelter_proto::http::error_code;
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::timeout;
use tracing::Instrument as _;
use treat::axum::http::StatusCode;

use crate::server::error::{ApiError, ApiResult};
use crate::server::project::Limits;
use crate::server::typeid::UserId;

/// Bytes of memory of the indexes of the unpublished packs in one request
/// ([`index_memory`](crate::server::index_memory)) from which on they share the room of all large
/// ones ([`Limits::max_index`]). Smaller ones have room of their own.
pub const LARGE_UPLOAD: u64 = 32 << 20;

/// How long work runs before it lets other work have its permit.
const TURN: Duration = Duration::from_secs(2);

/// How long the decoding of an upload may take, with its waits. `shl` waits longer (`ANSWER_TIMEOUT`
/// in its `client.rs`).
const DECODE_TIME: Duration = Duration::from_secs(45 * 60);

/// How long the check of a push may take, with its waits. No request waits for all of it.
const CHECK_TIME: Duration = Duration::from_secs(6 * 60 * 60);

/// Work that ran this long is long: that has only half of the places of [`STARTED`] work, so the
/// other half is soon free again.
const LONG: Duration = Duration::from_secs(60);

/// Uploads and checks that are started, for each that runs.
pub const STARTED: usize = 4;

/// Requests of one user that wait for others of theirs, with their bodies. More are refused at once.
const WAITING: usize = 32;

/// How long a request waits for others to end.
const WAIT: Duration = Duration::from_secs(60);

/// The permits, shared by all projects.
pub struct Work {
    pub ingest: Arc<Semaphore>,
    started: Arc<Semaphore>,
    long: Arc<Semaphore>,
    pub packs: Arc<Semaphore>,
    pub clones: Arc<Semaphore>,
    /// The room of large unpublished indexes, and that of small ones, in MiB.
    large_uploads: Arc<Semaphore>,
    small_uploads: Arc<Semaphore>,
    /// Held by a compaction: each holds many packs.
    pub compactions: Semaphore,
    uploads: PerUser,
    fetches: PerUser,
    queries: PerUser,
    checks: PerUser,
}

/// Permits for each user.
struct PerUser {
    count: usize,
    users: Mutex<HashMap<UserId, Weak<Semaphore>>>,
}

impl PerUser {
    fn new(count: usize) -> Self {
        Self {
            count: count.max(1),
            users: Mutex::default(),
        }
    }

    fn of(&self, user: &UserId) -> Arc<Semaphore> {
        let mut users = self.users.lock();
        match users.get(user).and_then(Weak::upgrade) {
            Some(limit) => limit,
            None => {
                users.retain(|_, limit| limit.strong_count() > 0);
                let limit = Arc::new(Semaphore::new(self.count));
                users.insert(user.clone(), Arc::downgrade(&limit));
                limit
            }
        }
    }

    async fn admit(&self, user: &UserId, busy: &str) -> ApiResult<OwnedSemaphorePermit> {
        let limit = self.of(user);
        // Each permit and each request that waits has the semaphore.
        if Arc::strong_count(&limit) > self.count + WAITING {
            return Err(uploads_busy(busy));
        }
        take(limit, 1, busy).await
    }
}

impl Work {
    pub fn new(limits: &Limits) -> Self {
        let permits = |count: usize| Arc::new(Semaphore::new(count.max(1)));
        Self {
            ingest: permits(limits.ingest_jobs),
            started: permits(limits.ingest_jobs.max(1) * STARTED),
            long: permits(limits.ingest_jobs.max(1) * STARTED / 2),
            packs: permits(limits.pack_jobs),
            clones: permits(limits.clone_builds),
            large_uploads: permits(mebibytes(limits.max_index) as usize),
            small_uploads: permits(
                mebibytes(limits.max_index / 4).max(mebibytes(LARGE_UPLOAD)) as usize
            ),
            compactions: Semaphore::new(1),
            uploads: PerUser::new(limits.user_uploads),
            fetches: PerUser::new(limits.user_fetches),
            queries: PerUser::new(limits.user_fetches),
            checks: PerUser::new(limits.user_uploads),
        }
    }

    /// [`run`]s the decoding of an upload. It fails with `503 timeout` after [`DECODE_TIME`].
    pub async fn decode<T, F>(&self, work: impl FnOnce() -> F + Send + 'static) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Future<Output = ApiResult<T>>,
    {
        self.ingest(DECODE_TIME, work).await
    }

    /// [`run`]s the check of a push. It fails with `503 timeout` after [`CHECK_TIME`].
    pub async fn check<T, F>(&self, work: impl FnOnce() -> F + Send + 'static) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Future<Output = ApiResult<T>>,
    {
        self.ingest(CHECK_TIME, work).await
    }

    async fn ingest<T, F>(
        &self,
        most: Duration,
        work: impl FnOnce() -> F + Send + 'static,
    ) -> ApiResult<T>
    where
        T: Send + 'static,
        F: Future<Output = ApiResult<T>>,
    {
        let work = async {
            let _started = self.started.acquire().await.map_err(ApiError::internal)?;
            run_within(&self.ingest, Some(self.long.clone()), work).await
        };
        timeout(most, work).await.unwrap_or_else(|_| {
            Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "timeout",
                "checking what was uploaded took too long; push it in parts",
            ))
        })
    }

    /// Room for one more fetch that is planned for a client of `user` alone, until its response is
    /// sent. It waits at most `patience`, and without one as long as it takes. Any number may wait,
    /// so whoever does must hold little.
    pub async fn admit_fetch(
        &self,
        user: &UserId,
        patience: Option<Duration>,
    ) -> ApiResult<OwnedSemaphorePermit> {
        let permit = self.fetches.of(user).acquire_owned();
        let permit = match patience {
            Some(patience) => timeout(patience, permit)
                .await
                .map_err(|_| uploads_busy("you have too many fetches running"))?,
            None => permit.await,
        };
        permit.map_err(ApiError::internal)
    }

    /// Room for the large body of a fetch of `user`.
    pub async fn admit_query(&self, user: &UserId) -> ApiResult<OwnedSemaphorePermit> {
        let busy = "you have too many fetches running";
        self.queries.admit(user, busy).await
    }

    /// Room for one more request of `user` that names packs. One that has it must not ask again.
    pub async fn admit_upload(&self, user: &UserId) -> ApiResult<OwnedSemaphorePermit> {
        let busy = "you have other uploads running";
        self.uploads.admit(user, busy).await
    }

    /// Room for one more check of packs of `user`. They go on when the request ends.
    pub async fn admit_check(&self, user: &UserId) -> ApiResult<OwnedSemaphorePermit> {
        let busy = "the server still checks other pushes of yours";
        self.checks.admit(user, busy).await
    }

    /// Room for unpublished indexes that take `bytes` of memory, at most [`Limits::max_index`].
    pub async fn admit_index(&self, bytes: u64) -> ApiResult<OwnedSemaphorePermit> {
        let (limit, busy) = match bytes > LARGE_UPLOAD {
            true => (
                &self.large_uploads,
                "the server is busy with other large uploads",
            ),
            false => (&self.small_uploads, "the server is busy with other uploads"),
        };
        take(limit.clone(), mebibytes(bytes), busy).await
    }
}

fn mebibytes(bytes: u64) -> u32 {
    bytes.div_ceil(1 << 20).try_into().unwrap_or(u32::MAX)
}

async fn take(limit: Arc<Semaphore>, count: u32, busy: &str) -> ApiResult<OwnedSemaphorePermit> {
    match timeout(WAIT, limit.acquire_many_owned(count)).await {
        Ok(Ok(permit)) => Ok(permit),
        Ok(Err(_)) | Err(_) => Err(uploads_busy(busy)),
    }
}

fn uploads_busy(busy: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        error_code::UPLOADS_BUSY,
        format!("{busy}; try again soon"),
    )
}

/// Runs the future that `work` makes on a blocking thread, once `limit` has a permit. When the
/// caller goes away, it stops at its next [`pause`], or wherever else it waits. There it also gives
/// the permit to other work after each [`TURN`].
pub async fn run<T, F>(
    limit: &Arc<Semaphore>,
    work: impl FnOnce() -> F + Send + 'static,
) -> ApiResult<T>
where
    T: Send + 'static,
    F: Future<Output = ApiResult<T>>,
{
    run_within(limit, None, work).await
}

/// [`run`] of work that needs a permit of `long` once it is [`LONG`].
async fn run_within<T, F>(
    limit: &Arc<Semaphore>,
    long: Option<Arc<Semaphore>>,
    work: impl FnOnce() -> F + Send + 'static,
) -> ApiResult<T>
where
    T: Send + 'static,
    F: Future<Output = ApiResult<T>>,
{
    let permit = limit.clone().acquire_owned().await;
    let permit = permit.map_err(ApiError::internal)?;
    let (caller, gone) = oneshot::channel::<()>();
    let limit = limit.clone();
    let runtime = Handle::current();
    let span = tracing::Span::current();
    let job = tokio::task::spawn_blocking(move || {
        runtime.block_on(
            async {
                tokio::select! {
                    biased;
                    _ = gone => Err(ApiError::internal("the request ended")),
                    done = in_turns(&limit, permit, long, work()) => done,
                }
            }
            .instrument(span),
        )
    });
    let done = job.await;
    drop(caller);
    done.map_err(ApiError::internal)?
}

async fn in_turns<T>(
    limit: &Arc<Semaphore>,
    mut permit: OwnedSemaphorePermit,
    long: Option<Arc<Semaphore>>,
    work: impl Future<Output = ApiResult<T>>,
) -> ApiResult<T> {
    let mut work = std::pin::pin!(work);
    let (mut ran, mut long_permit) = (Duration::ZERO, None);
    loop {
        let start = Instant::now();
        let done = poll_fn(|context| match work.as_mut().poll(context) {
            Poll::Ready(done) => Poll::Ready(Some(done)),
            Poll::Pending if start.elapsed() >= TURN => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        });
        if let Some(done) = done.await {
            return done;
        }
        ran += start.elapsed();
        if let Some(long) = &long
            && ran >= LONG
            && long_permit.is_none()
        {
            let Ok(permit) = long.clone().try_acquire_owned() else {
                return Err(uploads_busy("the server is busy with other long pushes"));
            };
            long_permit = Some(permit);
        }
        // Those who wait come first.
        drop(permit);
        let next = limit.clone().acquire_owned().await;
        permit = next.map_err(ApiError::internal)?;
    }
}

/// Lets the work of [`run`] stop here.
pub async fn pause() {
    tokio::task::yield_now().await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[tokio::test]
    async fn work_stops_when_its_caller_leaves() {
        let limit = Arc::new(Semaphore::new(1));
        let steps = Arc::new(AtomicUsize::new(0));
        let counted = steps.clone();
        let endless = run(&limit, move || async move {
            loop {
                counted.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
                pause().await;
            }
            #[expect(unreachable_code)]
            Ok(())
        });
        // The one async thread of the test stays free meanwhile, or this would never end.
        let started = async {
            while steps.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            _ = endless => unreachable!("the work has no end"),
            () = started => {}
        }
        // The permit comes back once the work has stopped.
        let next = run(&limit, || async { Ok(1) });
        let next = timeout(Duration::from_secs(5), next).await;
        assert_eq!(next.unwrap().unwrap(), 1);
    }

    #[tokio::test]
    async fn long_work_lets_other_work_run() {
        let limit = Arc::new(Semaphore::new(1));
        let long = run(&limit, || async {
            loop {
                std::thread::sleep(Duration::from_millis(1));
                pause().await;
            }
            #[expect(unreachable_code)]
            Ok(())
        });
        let short = async {
            while limit.available_permits() > 0 {
                tokio::task::yield_now().await;
            }
            for n in 0..2 {
                assert_eq!(run(&limit, move || async move { Ok(n) }).await.unwrap(), n);
            }
        };
        tokio::select! {
            _ = long => unreachable!("the work has no end"),
            done = timeout(Duration::from_secs(60), short) => done.unwrap(),
        }
    }

    #[tokio::test]
    async fn small_indexes_do_not_wait_for_large_ones() {
        let work = Work::new(&Limits {
            max_index: 2 * LARGE_UPLOAD,
            ..Limits::default()
        });
        let first = work.admit_index(LARGE_UPLOAD + 1).await.unwrap();
        let _small = work.admit_index(LARGE_UPLOAD).await.unwrap();
        let short = Duration::from_millis(50);
        for full in [LARGE_UPLOAD + 1, 1] {
            assert!(timeout(short, work.admit_index(full)).await.is_err());
        }
        drop(first);
        drop(work.admit_index(2 * LARGE_UPLOAD).await.unwrap());
    }
}
