//! The work of the serving process beside its requests, and the end of all of it.
//!
//! A server stops in two steps, which together take no longer than `--shutdown-secs`
//! ([`Background::serve`]):
//!
//! 1. At the signal, every loop ends after the pass it is in, and nothing claims another CI job. The
//!    port stays open while effects of this server run, which never run again once they are cut off:
//!    remote runners lose their jobs when the server doesn't answer for a minute.
//! 2. Then the port closes, and requests, passes and builds have [`DRAIN`] to finish. Apps that store data
//!    ([`Background::writing`]) may use all that is left of the time, as what they lose is gone.
//!
//! If effects take too long, the port closes while [`DRAIN`] is left, but at most half of the time, and the effects go on
//! until the end. The apps that store data end before that, while [`WRITING`] is left: nobody who needs the port waits for
//! them.
//!
//! What still runs then ends with the process: each piece of work must stand that, as it must stand a
//! crash, and [`Background::on_cut_off`] can say what it was. A second signal ends the process at once.
//!
//! A server that was replaced by another one ([`Background::fail`]) closes its port at once.

use std::future::Future;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::future::BoxFuture;
use parking_lot::Mutex;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use crate::AppState;

/// How long the port may be closed before the process ends. Of the minute that remote runners wait for
/// an answer, the next start needs the rest.
const DRAIN: Duration = Duration::from_secs(20);

/// How much is left for apps that store data, if effects take too long. Their disk can be slow.
const WRITING: Duration = Duration::from_secs(90);

/// How long an app has to end once its data is written.
const LAST_STEPS: Duration = Duration::from_secs(1);

/// How long the last words of [`Background::on_cut_off`] may take.
const LAST_WORDS: Duration = Duration::from_secs(1);

/// The tasks of the process that are no request, and the signals that end them.
#[derive(Clone, Default)]
pub struct Background {
    stopping: CancellationToken,
    /// Fires after `stopping`, once apps that store data have to end, and no later than `closing`.
    writing_out: CancellationToken,
    /// Fires after `stopping`, once the port closes.
    closing: CancellationToken,
    tasks: TaskTracker,
    /// The tasks that keep the port open.
    effects: TaskTracker,
    /// What may use all of the time.
    writing: TaskTracker,
    cut_off: Arc<Mutex<Vec<CutOff>>>,
    /// Why the server ends by itself.
    failure: Arc<OnceLock<String>>,
}

/// Logs what is cut off.
type CutOff = Box<dyn Fn() -> BoxFuture<'static, ()> + Send>;

impl AppState {
    /// [`Background::every`] with the state for each pass.
    pub(crate) fn every<F>(self, period: Duration, mut pass: impl FnMut(Self) -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let background = self.background.clone();
        background.every(period, move || pass(self.clone()));
    }
}

impl Background {
    /// Runs `task` on a task of its own, which the shutdown waits for.
    pub fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.tasks.spawn(task);
    }

    /// Runs `task`, which claims or runs effects, on a task of its own: the port stays open until it ends.
    pub fn spawn_effects(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.effects.spawn(task);
    }

    /// The shutdown waits as long as it may until the result is gone.
    pub fn writing(&self) -> TaskTrackerToken {
        self.writing.token()
    }

    /// The shutdown waits until the result is gone, as for a task.
    pub fn working(&self) -> TaskTrackerToken {
        self.tasks.token()
    }

    /// Runs `pass` now, and then again `period` after each start, or right after a pass that took
    /// longer, until the server stops.
    pub fn every<F>(&self, period: Duration, mut pass: impl FnMut() -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let stopping = self.stopping.clone();
        self.spawn(async move {
            let mut interval = tokio::time::interval(period);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            while stopping
                .run_until_cancelled(interval.tick())
                .await
                .is_some()
            {
                pass().await;
            }
        });
    }

    /// Runs `work` until it ends or the server stops, whichever is first. `None` if it was stopped.
    pub async fn until_stop<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.stopping.run_until_cancelled(work).await
    }

    /// Runs `work` until it ends or the port closes, whichever is first. `None` if it was stopped.
    pub async fn until_close<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        self.closing.run_until_cancelled(work).await
    }

    /// Whether the port closes or is closed.
    pub fn is_closing(&self) -> bool {
        self.closing.is_cancelled()
    }

    /// Completes when the server has to close its port.
    pub fn closed(&self) -> impl Future<Output = ()> + Send + 'static {
        self.closing.clone().cancelled_owned()
    }

    /// Fires once an app has to end, and none may start any more. One with `data` may need time to write that.
    pub fn end_of_apps(&self, data: bool) -> CancellationToken {
        match data {
            true => self.writing_out.clone(),
            false => self.closing.clone(),
        }
    }

    /// Whether the server stops, so that nothing new may start.
    pub fn is_stopping(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// Calls `log` if the process ends while something may still run.
    pub fn on_cut_off<F>(&self, log: impl Fn() -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.cut_off.lock().push(Box::new(move || Box::pin(log())));
    }

    async fn say_what_is_cut_off(&self) {
        let logs: Vec<_> = self.cut_off.lock().iter().map(|log| log()).collect();
        let _ = tokio::time::timeout(LAST_WORDS, futures::future::join_all(logs)).await;
    }

    /// Ends the loops, and keeps new work from starting.
    pub fn stop(&self) {
        self.stopping.cancel();
    }

    /// Stops the server, as it must not go on for the reason `why`. Its port closes now, whatever still runs: what people
    /// send to it would be lost.
    pub fn fail(&self, why: String) {
        tracing::error!("the server stops: {why}");
        let _ = self.failure.set(why);
        self.stop();
        self.closing.cancel();
    }

    /// Why the server ended by itself, if it did.
    pub fn failure(&self) -> Option<&str> {
        self.failure.get().map(String::as_str)
    }

    /// Runs `server`, which has to end once [`Background::closed`] completes, until the first of
    /// `signals`, and then stops as the module says, no longer than `limit` after it. A server that
    /// fails ends at once.
    pub async fn serve<E>(
        &self,
        server: impl Future<Output = Result<(), E>>,
        mut signals: Signals,
        limit: Duration,
    ) -> Result<(), E> {
        let all = async {
            server.await?;
            self.stop();
            self.effects.close();
            self.tasks.close();
            self.effects.wait().await;
            self.tasks.wait().await;
            Ok(())
        };
        let late = async {
            self.stopping.cancelled().await;
            let deadline = Instant::now() + limit;
            self.effects.close();
            self.writing.close();
            let while_open = |left: Duration| {
                tokio::time::timeout_at(deadline - left.min(limit / 2), self.effects.wait())
            };
            let _ = while_open(WRITING).await;
            self.writing_out.cancel();
            let _ = while_open(DRAIN).await;
            self.closing.cancel();
            tokio::time::sleep_until(deadline.min(Instant::now() + DRAIN)).await;
            if self.writing.is_empty() {
                return;
            }
            let written = tokio::time::timeout_at(deadline, self.writing.wait()).await;
            if written.is_ok() {
                // An app ends just after that, and then nothing is late.
                tokio::time::sleep_until(deadline.min(Instant::now() + LAST_STEPS)).await;
            }
        };
        let signaled = async {
            signals.next().await;
            tracing::info!(
                "stopping within {} seconds; another signal ends the server at once",
                limit.as_secs()
            );
            self.stop();
            let signal = signals.next().await;
            tracing::warn!("a second signal ends the server");
            self.say_what_is_cut_off().await;
            std::process::exit(128 + signal)
        };
        tokio::select! {
            ended = all => ended,
            () = late => {
                tracing::warn!(
                    effects = self.effects.len(),
                    tasks = self.tasks.len(),
                    "requests or jobs still ran when the time to stop was over; they end now"
                );
                self.say_what_is_cut_off().await;
                Ok(())
            }
            never = signaled => never,
        }
    }
}

/// SIGINT and SIGTERM. From [`Signals::new`] on, they no longer end the process by themselves.
pub struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    pub fn new() -> std::io::Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
        })
    }

    /// The number of the next one.
    async fn next(&mut self) -> i32 {
        tokio::select! {
            _ = self.interrupt.recv() => SignalKind::interrupt().as_raw_value(),
            _ = self.terminate.recv() => SignalKind::terminate().as_raw_value(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use treat::axum;

    use super::*;

    const LIMIT: Duration = Duration::from_millis(500);

    /// A server whose `/hang` never answers. Gives its address and what ends when it does.
    async fn server(
        background: &Background,
    ) -> (String, impl Future<Output = std::io::Result<()>>) {
        let router = axum::Router::new()
            .route("/", axum::routing::get(async || "ok"))
            .route("/hang", axum::routing::get(std::future::pending::<()>));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = axum::serve(listener, router).with_graceful_shutdown(background.closed());
        (url, server.into_future())
    }

    #[tokio::test]
    async fn a_hanging_call_and_job_end_with_the_limit() {
        let background = Background::default();
        let passes = Arc::new(AtomicUsize::new(0));
        background.every(Duration::from_millis(10), {
            let passes = passes.clone();
            move || {
                let passes = passes.clone();
                async move {
                    passes.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        background.spawn(std::future::pending());
        let (url, server) = server(&background).await;
        let client = async {
            let hanging = tokio::spawn(reqwest::get(format!("{url}/hang")));
            assert!(reqwest::get(&url).await.unwrap().status().is_success());
            while passes.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(!background.is_stopping());
            background.stop();
            let stopped = Instant::now();
            let ran = passes.load(Ordering::Relaxed);
            tokio::time::sleep(LIMIT / 2).await;
            assert!(passes.load(Ordering::Relaxed) <= ran + 1);
            (stopped, hanging)
        };
        let (served, (stopped, hanging)) = tokio::join!(
            background.serve(server, Signals::new().unwrap(), LIMIT),
            client
        );
        served.unwrap();
        assert!(stopped.elapsed() >= LIMIT);
        assert!(
            stopped.elapsed() < Duration::from_secs(10),
            "{:?}",
            stopped.elapsed()
        );
        hanging.abort();
    }

    #[tokio::test]
    async fn an_idle_server_stops_at_once_and_a_job_may_finish() {
        let background = Background::default();
        let done = Arc::new(AtomicUsize::new(0));
        background.every(Duration::from_secs(3600), || async {});
        background.spawn({
            let (background, done) = (background.clone(), done.clone());
            async move {
                assert!(
                    background
                        .until_stop(std::future::pending::<()>())
                        .await
                        .is_none()
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
                done.fetch_add(1, Ordering::Relaxed);
            }
        });
        let (_, server) = server(&background).await;
        let started = Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            background.stop();
        };
        let limit = Duration::from_secs(60);
        let (served, ()) = tokio::join!(
            background.serve(server, Signals::new().unwrap(), limit),
            stop
        );
        served.unwrap();
        assert_eq!(done.load(Ordering::Relaxed), 1);
        assert!(started.elapsed() < limit / 4);
    }

    #[tokio::test]
    async fn the_port_stays_open_while_an_effect_runs_and_closes_in_time() {
        for (effect, limit) in [(true, Duration::from_secs(60)), (false, LIMIT)] {
            let background = Background::default();
            let (finish, finished) = tokio::sync::oneshot::channel::<()>();
            background.spawn_effects(async move {
                let _ = finished.await;
            });
            let (url, server) = server(&background).await;
            let client = async {
                background.stop();
                tokio::time::sleep(LIMIT / 4).await;
                assert!(!background.is_closing());
                assert!(reqwest::get(&url).await.unwrap().status().is_success());
                // Without a finish, the limit closes the port.
                let kept = (!effect).then_some(finish);
                background.until_close(std::future::pending::<()>()).await;
                kept
            };
            let started = Instant::now();
            let signals = Signals::new().unwrap();
            let (served, _kept) = tokio::join!(background.serve(server, signals, limit), client);
            served.unwrap();
            assert!(reqwest::get(&url).await.is_err());
            assert!(started.elapsed() < Duration::from_secs(10));
        }
    }

    /// What only begins to end with the port, such as an app that has data to write, isn't left without time.
    #[tokio::test]
    async fn an_effect_leaves_time_for_what_ends_after_the_port() {
        let background = Background::default();
        background.spawn_effects(std::future::pending());
        let done = Arc::new(AtomicUsize::new(0));
        background.spawn({
            let (background, done) = (background.clone(), done.clone());
            async move {
                background.closed().await;
                tokio::time::sleep(LIMIT / 4).await;
                done.fetch_add(1, Ordering::Relaxed);
            }
        });
        let (_, server) = server(&background).await;
        background.stop();
        let served = background
            .serve(server, Signals::new().unwrap(), LIMIT)
            .await;
        served.unwrap();
        assert_eq!(done.load(Ordering::Relaxed), 1);
    }

    /// Stops `background` with `limit`. Gives how long that took, and whether something was cut off.
    async fn stopped(background: &Background, limit: Duration) -> (Duration, bool) {
        let cut_off = Arc::new(AtomicUsize::new(0));
        let to = cut_off.clone();
        background.on_cut_off(move || {
            to.fetch_add(1, Ordering::Relaxed);
            async {}
        });
        let closed = background.closed();
        let server = async {
            closed.await;
            Ok::<_, std::convert::Infallible>(())
        };
        background.stop();
        let started = Instant::now();
        let served = background.serve(server, Signals::new().unwrap(), limit);
        served.await.unwrap();
        (started.elapsed(), cut_off.load(Ordering::Relaxed) > 0)
    }

    /// An app whose data needs longer than all else ends in time, so nothing is cut off.
    #[tokio::test(start_paused = true)]
    async fn what_writes_long_and_ends_is_not_cut_off() {
        let background = Background::default();
        let writing = background.writing();
        let closed = background.closed();
        background.spawn(async move {
            closed.await;
            tokio::time::sleep(DRAIN * 3).await;
            drop(writing);
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
        let (took, cut_off) = stopped(&background, DRAIN * 10).await;
        assert!(!cut_off);
        assert!(took < DRAIN * 4, "{took:?}");
    }

    /// An app that stores data ends early, but neither the effect nor who needs the port notices.
    #[tokio::test(start_paused = true)]
    async fn an_app_with_data_takes_no_time_from_an_effect() {
        let limit = WRITING * 4;
        for has_app in [false, true] {
            let background = Background::default();
            if has_app {
                let writing = background.writing();
                let ends = background.end_of_apps(true).cancelled_owned();
                background.spawn(async move {
                    ends.await;
                    drop(writing);
                });
            }
            background.spawn_effects(tokio::time::sleep(limit - Duration::from_secs(5)));
            let started = Instant::now();
            let closed = background.closed();
            let port = async {
                closed.await;
                started.elapsed()
            };
            let ((took, cut_off), open) = tokio::join!(stopped(&background, limit), port);
            assert!(!cut_off, "after {took:?}");
            assert_eq!(open, limit - DRAIN);
        }
    }

    /// Only runs in a process of its own, which the test below starts.
    #[tokio::test]
    #[ignore = "waits for signals"]
    async fn hang_until_signaled() {
        let background = Background::default();
        // As a build of this server, after the HTTP server has drained.
        background.spawn(std::future::pending());
        let (_, server) = server(&background).await;
        let signals = Signals::new().unwrap();
        let steps = async {
            println!("ready");
            background.closed().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            println!("closed");
        };
        let limit = Duration::from_secs(60);
        let (served, ()) = tokio::join!(background.serve(server, signals, limit), steps);
        served.unwrap();
    }

    #[tokio::test]
    async fn a_second_signal_ends_the_process_at_once() {
        use tokio::io::{AsyncBufReadExt as _, BufReader};

        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--ignored", "--nocapture"])
            .arg("server::background::tests::hang_until_signaled")
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let pid = i32::try_from(child.id().unwrap()).unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ended = async {
            for (step, signal) in [("ready", libc::SIGTERM), ("closed", libc::SIGINT)] {
                while !lines.next_line().await.unwrap().unwrap().ends_with(step) {}
                // SAFETY: the child has not been waited for, so the ID is still its own.
                assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
            }
            child.wait().await.unwrap()
        };
        let ended = tokio::time::timeout(Duration::from_secs(15), ended).await;
        assert_eq!(ended.unwrap().code(), Some(128 + libc::SIGINT));
    }
}
