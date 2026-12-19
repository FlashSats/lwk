//! The owned Tokio runtimes the `esplora_async` methods run on.
//!
//! UniFFI drives `async` exported methods through `async_compat`: the
//! `async_runtime = "tokio"` exports are wrapped in `Compat`, which enters
//! async-compat's lazily created fallback runtime (single-threaded) before
//! the method body runs, and 0.31.2 offers no hook to configure that
//! runtime. A full scan is mostly CPU work (deriving scripts, unblinding
//! outputs, merging updates) interleaved with network waits; running it on
//! that fallback would occupy its only thread for the whole scan, stalling
//! `tip()`, `broadcast()` and every other call of the same client. The
//! async client methods therefore spawn their work on the owned
//! multi-threaded runtime below.
//!
//! The `*_async` wallet operations (`Wollet`, `TxBuilder`, `Signer`) instead
//! run on a second, separate owned runtime (1 worker, at most 8 blocking
//! threads): its blocking pool's bound (8) is independent of the async
//! clients' worker count (cores/2, clamped 2..=4), so a long proof
//! generation cannot occupy the threads a scan needs, nor a scan the
//! threads proofs need. See `run_blocking`.

use std::sync::Mutex;

use crate::LwkError;

static RUNTIME: Mutex<Option<&'static tokio::runtime::Runtime>> = Mutex::new(None);

/// The runtime the async client methods spawn their work on, built on first use.
///
/// It is owned by this crate (not `tokio::runtime::Handle::current()`) because the
/// current runtime is UniFFI/`async_compat`'s fallback current-thread runtime,
/// created before the method bodies run.
///
/// A failed build is not cached: the error is returned to that caller and
/// the next call retries the build. (OnceLock's `get_or_try_init`, the
/// usual primitive for this, is not stable yet on this toolchain.)
pub(crate) fn runtime() -> Result<&'static tokio::runtime::Runtime, LwkError> {
    let mut slot = RUNTIME.lock()?;
    if let Some(rt) = *slot {
        return Ok(rt);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads())
        .thread_name("lwk-async")
        .enable_all()
        .build()
        .map_err(|e| LwkError::Generic {
            msg: format!("failed to build async runtime: {e}"),
        })?;
    let rt: &'static _ = Box::leak(Box::new(rt));
    *slot = Some(rt);
    Ok(rt)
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

/// Run a synchronous (CPU- or disk-bound) operation on the blocking pool.
///
/// Used by the `*_async` methods of `Wollet`, `TxBuilder` and `Signer`, which
/// perform the very same operation as their synchronous counterparts (same
/// inputs, same errors) but dispatch the work with `spawn_blocking` so the
/// calling thread never blocks on proof generation, signing or encrypted
/// state I/O. Arguments are cloned on the calling thread before dispatch
/// (a deep clone of the update or PSET, an `Arc` clone of the signer),
/// unlike the operation itself.
///
/// An owned runtime is needed for the same reason as [`runtime()`] above:
/// UniFFI/async-compat creates its fallback runtime (512 blocking threads
/// by default) *before* the method body runs, so configuring that fallback
/// from inside the body would always be too late.
///
/// Cancellation and locking, unlike the async Esplora clients: dropping the
/// future (UniFFI coroutine/Task cancellation) does not stop work already
/// dispatched to the blocking pool — it runs to completion detached, so a
/// cancelled `finish_async` still consumes the builder and a cancelled
/// `apply_update_async` still applies and persists. The wallet or builder
/// mutex is held for the whole operation, so sync calls on the same object
/// wait until it finishes. Caller-provided store callbacks run on a pool
/// thread, not on the calling thread, and a callback must not block
/// waiting for another `*_async` call: UNVERIFIED: with the pool capped at
/// 8, enough such waits can starve the pool and deadlock.
///
/// A panic inside the closure surfaces as `LwkError::Generic` with a
/// "blocking task failed: ..." message, not as the error the sync path
/// would return, and may leave the wallet or builder mutex poisoned.
///
/// The closure must own everything it needs: locks are taken (and released)
/// inside it, never held across the await.
pub(crate) async fn run_blocking<F, T>(work: F) -> Result<T, LwkError>
where
    F: FnOnce() -> Result<T, LwkError> + Send + 'static,
    T: Send + 'static,
{
    blocking_runtime()?
        .handle()
        .spawn_blocking(work)
        .await
        .map_err(|e| LwkError::Generic {
            msg: format!("blocking task failed: {e}"),
        })?
}

/// The owned, lazily built runtime whose blocking pool runs every `*_async`
/// operation. It is built on first use, from whichever thread calls first,
/// and lives for the rest of the process. Only the blocking pool is used
/// (no I/O or time drivers are enabled): the single worker thread just
/// keeps the runtime parked, and dispatching on its handle works from any
/// calling context, Tokio or not. The pool is capped at 8 threads: enough
/// for concurrent UI calls (balance, address, finish) to overlap, few
/// enough that a mobile thread budget is not blown by queued calls.
///
/// A failed build is not cached: the error is returned to that caller and
/// the next call retries the build.
fn blocking_runtime() -> Result<&'static tokio::runtime::Runtime, LwkError> {
    static BLOCKING_RUNTIME: Mutex<Option<&'static tokio::runtime::Runtime>> = Mutex::new(None);
    let mut slot = BLOCKING_RUNTIME.lock()?;
    if let Some(rt) = *slot {
        return Ok(rt);
    }
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder
        .worker_threads(1)
        .max_blocking_threads(8)
        .thread_name("lwk-blocking");
    let rt = builder.build().map_err(|e| LwkError::Generic {
        msg: format!("cannot build the async blocking runtime: {e}"),
    })?;
    let rt: &'static _ = Box::leak(Box::new(rt));
    *slot = Some(rt);
    Ok(rt)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{blocking_runtime, run_blocking, run_on_tokio, runtime, worker_threads};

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

    #[test]
    fn run_blocking_runs_on_a_blocking_pool_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .build()
            .unwrap();

        let test_thread = std::thread::current().id();
        let (work, worker_thread) = rt.block_on(async move {
            let worker_thread = blocking_runtime()
                .unwrap()
                .handle()
                .spawn(async { std::thread::current().id() })
                .await
                .unwrap();
            let work = run_blocking(move || Ok((std::thread::current().id(), 41 + 1))).await;
            (work, worker_thread)
        });
        let (work_thread, value) = work.unwrap();

        assert_eq!(value, 42);
        assert_ne!(work_thread, test_thread);
        assert_ne!(work_thread, worker_thread);
    }

    #[test]
    fn blocking_pool_is_capped() {
        let runtime = blocking_runtime().unwrap();
        let handles: Vec<_> = (0..16)
            .map(|_| {
                runtime.handle().spawn_blocking(|| {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    std::thread::current().id()
                })
            })
            .collect();
        let ids: std::collections::HashSet<_> = runtime.block_on(async move {
            let mut ids = std::collections::HashSet::new();
            for h in handles {
                ids.insert(h.await.unwrap());
            }
            ids
        });
        assert!(ids.len() > 1, "tasks did not run concurrently: {ids:?}");
        assert!(ids.len() <= 8, "pool spawned {} threads", ids.len());
    }

    /// Dropping the future returned by `run_on_tokio` aborts the spawned task
    /// promptly: the task future is dropped, so its `Drop` values run. Pins the
    /// cancellation behavior documented on the async client methods.
    #[test]
    fn dropping_the_future_aborts_the_task_promptly() {
        use std::future::Future;

        /// Sets `started` when constructed and `dropped` when dropped.
        struct DropProbe {
            dropped: Arc<AtomicBool>,
        }
        impl DropProbe {
            fn new(started: Arc<AtomicBool>, dropped: Arc<AtomicBool>) -> Self {
                started.store(true, Ordering::SeqCst);
                Self { dropped }
            }
        }
        impl Drop for DropProbe {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let task_started = Arc::clone(&started);
        let task_dropped = Arc::clone(&dropped);
        let mut fut = Box::pin(run_on_tokio(async move {
            let _probe = DropProbe::new(task_started, task_dropped);
            std::future::pending::<Result<(), crate::LwkError>>().await
        }));

        let waker = std::task::Waker::noop();
        let poll = fut
            .as_mut()
            .poll(&mut std::task::Context::from_waker(waker));
        assert!(
            matches!(poll, std::task::Poll::Pending),
            "run_on_tokio resolved while the task was still pending"
        );

        // The task must have started (constructing the probe) before the future
        // is dropped: aborting a task that never ran would not run any `Drop`.
        let deadline = Instant::now() + Duration::from_millis(200);
        while !started.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "spawned task did not start within 200ms"
            );
            std::thread::sleep(Duration::from_millis(1));
        }

        drop(fut);

        let deadline = Instant::now() + Duration::from_millis(200);
        while !dropped.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "dropping the run_on_tokio future did not abort the task within 200ms"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
