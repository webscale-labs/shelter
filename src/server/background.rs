//! The work of the serving process beside its requests, and the end of all of it.
//!
//! A server stops in two steps, which together take no longer than `--shutdown-secs`
//! ([`Background::serve`]):
//!
//! 1. At the signal, every loop ends after the pass it is in, and nothing claims another CI job. The
//!    port stays open while effects of this server run, which never run again once they are cut off:
//!    remote runners lose their jobs when the server doesn't answer for a minute.
//! 2. Then the port closes, and requests, passes and builds have [`DRAIN`] to finish.
//!
//! What still runs then ends with the process: each piece of work must stand that, as it must stand a
//! crash. A second signal ends the process at once.

use std::future::Future;
use std::time::Duration;

use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::AppState;

/// How long the port may be closed before the process ends. Of the minute that remote runners wait for
/// an answer, the next start needs the rest.
const DRAIN: Duration = Duration::from_secs(20);

/// The tasks of the process that are no request, and the signals that end them.
#[derive(Clone, Default)]
pub struct Background {
    stopping: CancellationToken,
    /// Fires after `stopping`, once the port closes.
    closing: CancellationToken,
    tasks: TaskTracker,
    /// The tasks that keep the port open.
    effects: TaskTracker,
}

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

    /// Whether the server stops, so that nothing new may start.
    pub fn is_stopping(&self) -> bool {
        self.stopping.is_cancelled()
    }

    /// Ends the loops, and keeps new work from starting.
    pub fn stop(&self) {
        self.stopping.cancel();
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
            let _ = tokio::time::timeout_at(deadline, self.effects.wait()).await;
            self.closing.cancel();
            tokio::time::sleep_until(deadline.min(Instant::now() + DRAIN)).await;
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
    use std::sync::Arc;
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
                tokio::time::sleep(LIMIT / 2).await;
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
