//! The owned multi-thread Tokio runtime the `esplora_async` clients run on.
//!
//! UniFFI drives `async` exported methods on a runtime it creates before the
//! method bodies run: when no `uniffi::export(async_runtime = ...)` runtime is
//! configured this falls back to `async_compat`'s single-threaded runtime. A
//! full scan is mostly CPU work (deriving scripts, unblinding outputs, merging
//! updates) interleaved with network waits; running it on that fallback would
//! occupy its only thread for the whole scan, stalling `tip()`, `broadcast()`
//! and every other call of the same client. The methods therefore spawn their
//! work on this owned multi-threaded runtime instead.

use std::sync::OnceLock;

use crate::LwkError;

static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();

/// The runtime the async client methods spawn their work on, built on first use.
///
/// It is owned by this crate (not `tokio::runtime::Handle::current()`) because the
/// current runtime is UniFFI/`async_compat`'s fallback current-thread runtime,
/// created before the method bodies run.
pub(crate) fn runtime() -> Result<&'static tokio::runtime::Runtime, LwkError> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads())
                .thread_name("lwk-async")
                .enable_all()
                .build()
                .map_err(|e| format!("failed to build async runtime: {e}"))
        })
        .as_ref()
        .map_err(|msg| LwkError::Generic { msg: msg.clone() })
}

/// The number of worker threads of the owned runtime: half the available
/// parallelism, clamped to `2..=4`.
///
/// At least 2, so `tip()` and `broadcast()` always make progress while a
/// CPU-bound scan runs even on 2-core devices; at most 4, so high-core desktops
/// don't spawn idle workers. The host app keeps the remaining cores for its
/// UI/JS threads.
fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 4))
        .unwrap_or(2)
}

/// Run `fut` on the owned runtime, aborting it if the returned future is dropped.
pub(crate) async fn run_on_tokio<F, T>(fut: F) -> Result<T, LwkError>
where
    F: std::future::Future<Output = Result<T, LwkError>> + Send + 'static,
    T: Send + 'static,
{
    struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);
    impl<T> Drop for AbortOnDrop<T> {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let mut handle = AbortOnDrop(runtime()?.handle().spawn(fut));
    (&mut handle.0).await.map_err(|e| LwkError::Generic {
        msg: format!("async task failed: {e}"),
    })?
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{runtime, worker_threads};

    /// The owned runtime runs `worker_threads()` CPU-bound tasks concurrently:
    /// each task spins without yielding until all of them have incremented the
    /// counter, which is only possible if at least that many worker threads run
    /// them at the same time. On a current-thread runtime the first task would
    /// hold the only thread and the rendezvous would hit the deadline.
    #[test]
    fn cpu_overlap() {
        let workers = worker_threads();
        let rt = runtime().unwrap();
        let counter = Arc::new(AtomicUsize::new(0));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut handles = Vec::new();
        for _ in 0..workers {
            let counter = Arc::clone(&counter);
            handles.push(rt.spawn(async move {
                counter.fetch_add(1, Ordering::SeqCst);
                while counter.load(Ordering::SeqCst) < workers {
                    assert!(
                        Instant::now() < deadline,
                        "rendezvous deadline exceeded, saw {} of {workers}",
                        counter.load(Ordering::SeqCst)
                    );
                    std::hint::spin_loop();
                }
                counter.load(Ordering::SeqCst)
            }));
        }
        for handle in handles {
            let observed = rt.block_on(handle).unwrap();
            assert_eq!(observed, workers);
        }
    }
}
