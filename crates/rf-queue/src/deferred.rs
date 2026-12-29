//! Bounded, request-local deferred execution used by the HTTP adapter.
//! Only the trace identifier crosses the request boundary.

use crate::{Job, Jobs, QueueError};
use futures::{future::BoxFuture, FutureExt};
use std::{cell::RefCell, future::Future, panic::AssertUnwindSafe, sync::Arc, time::Duration};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::Instrument;
use uuid::Uuid;

const MAX_PER_REQUEST: usize = 32;
const MAX_IN_FLIGHT: u32 = 1024;

#[derive(Clone)]
pub struct DeferredExecutor(Arc<Semaphore>);

impl Default for DeferredExecutor {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(MAX_IN_FLIGHT as usize)))
    }
}

struct PendingRequest {
    executor: DeferredExecutor,
    work: RefCell<Vec<DeferredJob>>,
}

struct DeferredJob {
    work: BoxFuture<'static, ()>,
    _permit: OwnedSemaphorePermit,
}

pub struct DeferredBatch(Vec<DeferredJob>);

tokio::task_local! {
    static REQUEST: PendingRequest;
}

impl DeferredExecutor {
    /// Collect jobs while the handler runs. Cancellation drops them together
    /// with the request, even when the router aborts a timed out handler.
    pub async fn collect<F: Future>(&self, handler: F) -> (F::Output, DeferredBatch) {
        let request = PendingRequest {
            executor: self.clone(),
            work: RefCell::default(),
        };
        REQUEST
            .scope(request, async {
                let output = handler.await;
                let work = REQUEST.with(|request| request.work.take());
                (output, DeferredBatch(work))
            })
            .await
    }

    /// After draining HTTP connections, wait for work spawned by this server.
    pub async fn drain(&self) {
        let _all_permits = self.0.acquire_many(MAX_IN_FLIGHT).await;
    }
}

impl DeferredBatch {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Start at most one task per response. Neither the request scope nor
    /// its credentials are installed in the spawned task.
    pub fn start(self) {
        if self.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::error!("discarding deferred jobs outside a Tokio runtime");
            return;
        };
        runtime.spawn(async move {
            tokio::task::yield_now().await;
            for job in self.0 {
                // Each job gets a fresh memo, including two from one response.
                rf_cache::with_memo_scope(job.work).await;
            }
        });
    }
}

impl Jobs {
    /// Run a short, non-durable job in this process after the HTTP body
    /// completes. Requires an `rf::Application` request. Handler errors,
    /// cancellation, incomplete bodies and statuses >= 400 discard the jobs.
    /// The server cannot confirm that a remote client received the bytes.
    ///
    /// Executes once, in submission order, with the request trace identifier
    /// and the job timeout. There is no queue driver, worker, retry, or
    /// persistence. Use [`Jobs::enqueue`] for delivery across restarts.
    /// Capacity is limited to 32 per request and 1024 per application.
    pub fn dispatch_after_response<J: Job + 'static>(job: J) -> Result<String, QueueError> {
        let id = Uuid::new_v4();
        let trace_id = rf_core::current_trace_id();
        let future = async move {
            // Construct user futures inside the unwind boundary as well.
            let run = async {
                let limit = job.timeout().max(Duration::from_millis(1));
                tokio::time::timeout(limit, job.handle()).await
            };
            match AssertUnwindSafe(run).catch_unwind().await {
                Ok(Ok(Ok(()))) => {}
                Ok(Ok(Err(_))) => tracing::error!("deferred job failed"),
                Ok(Err(_)) => tracing::error!("deferred job timed out"),
                Err(_) => tracing::error!("deferred job panicked"),
            }
        };
        REQUEST
            .try_with(|request| {
                let mut work = request.work.borrow_mut();
                if work.len() >= MAX_PER_REQUEST {
                    return Err(QueueError::WorkerError(
                        "deferred request limit exceeded".into(),
                    ));
                }
                let permit = request
                    .executor
                    .0
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| {
                        QueueError::WorkerError("deferred application limit exceeded".into())
                    })?;
                let span = tracing::info_span!("queue.deferred", job_id = %id, ?trace_id);
                work.push(DeferredJob {
                    work: rf_core::scope_trace_id(trace_id, future)
                        .instrument(span)
                        .boxed(),
                    _permit: permit,
                });
                Ok(id.to_string())
            })
            .map_err(|_| {
                QueueError::ConfigError(
                    "dispatch_after_response requires an active rf::Application request".into(),
                )
            })?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Serialize, Deserialize)]
    struct Count {
        #[serde(skip)]
        counter: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Job for Count {
        fn job_type(&self) -> &'static str {
            "counter"
        }
        async fn handle(&self) -> Result<(), QueueError> {
            self.counter.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn limits_and_cancellation_release_all_capacity_without_starting_jobs() {
        let executor = DeferredExecutor::default();
        let count = Arc::new(AtomicUsize::new(0));
        let submit = || {
            Jobs::dispatch_after_response(Count {
                counter: count.clone(),
            })
        };
        let (_, batch) = executor
            .collect(async {
                for _ in 0..MAX_PER_REQUEST {
                    submit().unwrap();
                }
                assert!(matches!(submit(), Err(QueueError::WorkerError(_))));
            })
            .await;
        assert_eq!(
            executor.0.available_permits(),
            MAX_IN_FLIGHT as usize - MAX_PER_REQUEST
        );
        drop(batch);
        let all = executor.0.acquire_many(MAX_IN_FLIGHT).await.unwrap();
        executor
            .collect(async {
                assert!(matches!(submit(), Err(QueueError::WorkerError(_))));
            })
            .await;
        drop(all);
        {
            let handler = executor.collect(async {
                submit().unwrap();
                std::future::pending::<()>().await;
            });
            tokio::pin!(handler);
            assert!(futures::poll!(&mut handler).is_pending());
            assert_eq!(executor.0.available_permits(), MAX_IN_FLIGHT as usize - 1);
            assert!(matches!(submit(), Err(QueueError::ConfigError(_))));
        }
        assert_eq!(executor.0.available_permits(), MAX_IN_FLIGHT as usize);
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn nested_requests_are_isolated_and_drain_waits_for_completed_work() {
        let executor = DeferredExecutor::default();
        let count = Arc::new(AtomicUsize::new(0));
        let submit = || {
            Jobs::dispatch_after_response(Count {
                counter: count.clone(),
            })
            .unwrap()
        };
        let (_, batch) = executor
            .collect(async {
                submit();
                let (_, other) = executor
                    .collect(async {
                        submit();
                    })
                    .await;
                drop(other);
                submit();
            })
            .await;
        let drain = executor.drain();
        tokio::pin!(drain);
        assert!(futures::poll!(&mut drain).is_pending());
        batch.start();
        tokio::time::timeout(Duration::from_secs(5), drain)
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
