//! A reusable, deadlock-safe sync-over-async bridge.
//!
//! ## Why this exists
//!
//! Several RustForge facades expose a **synchronous** API (`Cache::get`,
//! `Mail::to(..).send(..)`, `Storage::put`, …) while their real drivers are
//! `async` (Redis, lettre SMTP, the AWS S3 client, …). Bridging sync → async
//! naively is a well-known footgun:
//!
//! - Calling [`tokio::runtime::Runtime::block_on`] from a thread that is *already*
//!   running inside a Tokio runtime panics with
//!   *"Cannot start a runtime from within a runtime"*.
//! - `futures::executor::block_on` on a Tokio future can deadlock, because the
//!   future may depend on Tokio's reactor/timer which isn't being driven.
//!
//! [`AsyncBridge`] sidesteps both problems. It owns **one dedicated, long-lived
//! OS thread** running its own *current-thread* Tokio runtime. Sync callers submit
//! an async job over a channel and block on a reply channel. Because the future
//! runs on a *separate* thread with a *separate* runtime, blocking the caller
//! thread never blocks the executor that is making progress — so it is safe to
//! call [`AsyncBridge::block_on`] from **plain sync code** *and* from **inside an
//! existing Tokio runtime** (a request handler, a spawned task, `#[tokio::main]`).
//!
//! This is the single, shared implementation extracted from what used to be
//! duplicated verbatim in `rf-cache`, `rf-mail` and `rf-storage`; each of those
//! crates now re-exports [`AsyncBridge`] from here and builds its own
//! sync-over-async wrapper (`BridgedCache`, `BridgedMailer`, `BridgedStorage`) on
//! top of it.
//!
//! ```rust
//! use rf_async_bridge::AsyncBridge;
//! use std::time::Duration;
//!
//! let bridge = AsyncBridge::new();
//!
//! // From plain sync context:
//! let n = bridge.block_on(async {
//!     tokio::time::sleep(Duration::from_millis(1)).await;
//!     2 + 2
//! });
//! assert_eq!(n, 4);
//! ```

use std::future::Future;
use std::pin::Pin;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use tokio::sync::mpsc as tokio_mpsc;

/// Resolve a script operation on the caller's thread, including borrowed and
/// non-Send futures. Moving it to the bridge worker would lose thread-local
/// database transactions. A separate Tokio worker drives timers and I/O even
/// if the caller is inside a single-threaded runtime.
///
/// This blocks the caller. Do not wait on tasks that need the blocked thread
/// to progress. Prefer the regular async API in servers.
#[track_caller]
pub fn run_script<F: Future>(future: F) -> F::Output {
    use std::sync::OnceLock;
    use tokio::runtime::{Builder, Handle, Runtime, RuntimeFlavor};

    tokio::task_local! { static IN_SCRIPT: (); }
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    // A nested operation is already inside the script runtime context. The
    // caller may actually be on a current-thread executor where block_in_place
    // would panic despite the entered handle reporting MultiThread.
    if IN_SCRIPT.try_with(|_| ()).is_ok() {
        return futures_lite::future::block_on(tokio::task::unconstrained(future));
    }
    let run = || {
        let runtime = RUNTIME.get_or_init(|| {
            Builder::new_multi_thread()
                .worker_threads(1)
                .thread_name("rf-script")
                .enable_all()
                .build()
                .expect("could not start the RustForge script runtime")
        });
        let _guard = runtime.enter();
        // An outer Tokio task cannot replenish its cooperative budget while
        // synchronously waiting. The local executor also supports nested calls.
        IN_SCRIPT.sync_scope((), || {
            futures_lite::future::block_on(tokio::task::unconstrained(future))
        })
    };
    if Handle::try_current().is_ok_and(|h| h.runtime_flavor() == RuntimeFlavor::MultiThread) {
        tokio::task::block_in_place(run)
    } else {
        run()
    }
}

/// A type-erased, `Send`, `'static` unit-future executed on the bridge worker.
type BridgeJob = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

/// A deadlock-safe sync-over-async bridge backed by a dedicated worker thread.
///
/// Clone cheaply: clones share the same worker thread and job queue.
#[derive(Clone)]
pub struct AsyncBridge {
    sender: tokio_mpsc::UnboundedSender<BridgeJob>,
    // Held purely for its `Drop`: shared so cloning the bridge doesn't try to
    // join the thread twice, and so the worker is only torn down once the last
    // handle is dropped.
    #[allow(dead_code)]
    worker: std::sync::Arc<WorkerGuard>,
}

/// Joins the worker thread when the last [`AsyncBridge`] handle is dropped.
struct WorkerGuard {
    handle: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        // The `sender` inside `AsyncBridge` has already been dropped by the time
        // the last `Arc<WorkerGuard>` drops, so the worker's `recv()` returns
        // `None`, its loop exits and the runtime shuts down. Join to be tidy.
        if let Some(handle) = self.handle.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

impl AsyncBridge {
    /// Spawn the dedicated worker thread and its current-thread Tokio runtime.
    ///
    /// # Panics
    ///
    /// Panics only if the OS refuses to spawn the worker thread or the worker
    /// cannot build its Tokio runtime — both are unrecoverable setup failures.
    pub fn new() -> Self {
        let (sender, mut receiver) = tokio_mpsc::unbounded_channel::<BridgeJob>();

        let handle = std::thread::Builder::new()
            .name("rf-async-bridge".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("rf-async-bridge failed to build its runtime");

                rt.block_on(async move {
                    // Drive each submitted job as a task so multiple in-flight
                    // jobs make progress concurrently on this single thread.
                    while let Some(job) = receiver.recv().await {
                        tokio::spawn(job);
                    }
                });
            })
            .expect("rf-async-bridge failed to spawn its worker thread");

        Self {
            sender,
            worker: std::sync::Arc::new(WorkerGuard {
                handle: std::sync::Mutex::new(Some(handle)),
            }),
        }
    }

    /// Run `fut` to completion on the bridge worker and block the current thread
    /// until it produces a value.
    ///
    /// Safe to call from plain sync code *and* from inside a running Tokio
    /// runtime: unlike `Runtime::block_on`, it never touches the caller's
    /// ambient runtime, so it cannot panic with "runtime within a runtime" nor
    /// deadlock the executor.
    ///
    /// # Panics
    ///
    /// Panics if the worker thread has died (e.g. the submitted future panicked
    /// before replying), surfacing the failure to the caller rather than
    /// blocking forever.
    pub fn block_on<F>(&self, fut: F) -> F::Output
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let (reply_tx, reply_rx) = std_mpsc::sync_channel::<F::Output>(1);

        let job: BridgeJob = Box::pin(async move {
            let output = fut.await;
            // Receiver may have gone away only if the caller was cancelled; ignore.
            let _ = reply_tx.send(output);
        });

        self.sender
            .send(job)
            .expect("rf-async-bridge worker is not running");

        reply_rx
            .recv()
            .expect("rf-async-bridge worker dropped the reply (job panicked?)")
    }
}

impl Default for AsyncBridge {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test(flavor = "current_thread")]
    async fn nested_script_can_borrow_local_state_and_drive_timers() {
        let value = std::rc::Rc::new(std::cell::Cell::new(0));
        run_script(async {
            run_script(async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                value.set(42);
            });
        });
        assert_eq!(value.get(), 42);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn script_completes_on_a_tokio_worker() {
        let result = tokio::spawn(async {
            run_script(async { tokio::spawn(async { 42 }).await.unwrap() })
        });
        assert_eq!(result.await.unwrap(), 42);
    }

    #[test]
    fn block_on_from_plain_sync_runs_real_async_op() {
        let bridge = AsyncBridge::new();
        let result = bridge.block_on(async {
            // A REAL async op: Tokio timer must be driven by the worker runtime.
            tokio::time::sleep(Duration::from_millis(20)).await;
            21 * 2
        });
        assert_eq!(result, 42);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_on_from_inside_tokio_runtime_does_not_deadlock() {
        let bridge = AsyncBridge::new();
        // Call the BLOCKING bridge from inside a spawned Tokio task. With a naive
        // Runtime::block_on this panics; here it must return the value.
        let handle = tokio::task::spawn_blocking(move || {
            bridge.block_on(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                "from-inside-runtime"
            })
        });
        let out = handle.await.unwrap();
        assert_eq!(out, "from-inside-runtime");
    }

    #[test]
    fn concurrent_jobs_make_progress_together() {
        // Prove the worker drives jobs concurrently (each sleeps 100ms; 8 of them
        // should finish well under 800ms if they overlap on the runtime).
        let bridge = AsyncBridge::new();
        let counter = Arc::new(AtomicU32::new(0));
        let start = std::time::Instant::now();
        let mut threads = Vec::new();
        for _ in 0..8 {
            let b = bridge.clone();
            let c = counter.clone();
            threads.push(std::thread::spawn(move || {
                b.block_on(async move {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    c.fetch_add(1, Ordering::SeqCst);
                });
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(counter.load(Ordering::SeqCst), 8);
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "jobs did not overlap: {:?}",
            start.elapsed()
        );
    }
}
