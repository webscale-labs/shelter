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

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn timers_work_under_a_foreign_executor() {
        let value = futures::executor::block_on(net(async {
            tokio::time::sleep(Duration::from_millis(1)).await;
            tokio::spawn(async { 42 }).await.unwrap()
        }));
        assert_eq!(value, 42);
    }
}
