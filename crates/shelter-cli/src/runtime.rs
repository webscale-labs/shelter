//! The tokio runtime behind Shelter's network I/O.
//!
//! jj-cli drives commands with a plain executor (`pollster`), but reqwest
//! needs a tokio reactor and timers. [`net`] polls a future with a shared
//! multi-threaded runtime entered, so tokio resources created inside it
//! register with that runtime, whose worker threads drive I/O and timers.
//! The runtime is entered only while polling such futures, so jj code that
//! starts its own runtime (`jj run`) is unaffected.

use std::pin::pin;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use jj_cli::command_error::{CommandError, user_error};

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("shelter-net")
        .enable_all()
        .build()
        .expect("failed to start the network runtime")
});

/// Runs `future` with the network runtime entered on every poll.
pub async fn net<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    std::future::poll_fn(|cx| {
        let _guard = RUNTIME.enter();
        future.as_mut().poll(cx)
    })
    .await
}

/// [`net`] of a request whose failure is the command's.
pub async fn ask<T>(request: impl Future<Output = anyhow::Result<T>>) -> Result<T, CommandError> {
    net(request).await.map_err(user_error)
}

/// Waits for `duration`. A timer made outside [`net`] would panic.
pub async fn sleep(duration: Duration) {
    net(async { tokio::time::sleep(duration).await }).await;
}

static EXIT_CODE: AtomicU8 = AtomicU8::new(0);

/// Makes the process end with `code` when the command succeeds, such as the status of a command
/// that it ran for the user. jj knows only its own exit codes.
pub fn set_exit_code(code: u8) {
    EXIT_CODE.store(code, Ordering::Relaxed);
}

/// The code of [`set_exit_code`], or 0.
pub fn exit_code() -> u8 {
    EXIT_CODE.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timers_work_under_a_foreign_executor() {
        let value = futures::executor::block_on(net(async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            tokio::spawn(async { 42 }).await.unwrap()
        }));
        assert_eq!(value, 42);
        futures::executor::block_on(sleep(Duration::from_millis(1)));
    }
}
