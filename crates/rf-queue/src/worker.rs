//! Worker for processing queued jobs

use crate::error::{QueueError, QueueResult};
use crate::job::Job;
use crate::queue::{JobOutcome, JobReservation, Queue};
use crate::worker_events::{JobAttempt, JobException, WorkerEvent, WorkerEventKind};
use crate::{ExceptionStore, ExceptionTransition};
use futures::future::FutureExt;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::sleep;
use tracing::Instrument;

/// The outcome a worker successfully recorded for one reservation.
/// Excludes error details and payloads so it can also be used for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkOutcome {
    /// The handler completed and the queue accepted the acknowledgement.
    Completed,
    /// The queue accepted a retry. A later pass may handle it.
    Retried,
    /// The queue accepted a terminal failure.
    Failed,
}

/// Best-effort extraction of a human-readable message from a caught panic
/// payload (the `Box<dyn Any>` produced by `catch_unwind`).
fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

type JobHandler = Arc<dyn Fn(Vec<u8>) -> JobHandlerFuture + Send + Sync>;
type JobHandlerFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), QueueError>> + Send>>;

type EventListener = Box<dyn Fn(&WorkerEvent) + Send + Sync>;

struct Execution {
    outcome: JobOutcome,
    exception: Option<JobException>,
    duration: Option<Duration>,
    release_after: Option<Duration>,
}

impl Execution {
    fn rejected(exception: JobException, message: &'static str) -> Self {
        Self {
            outcome: JobOutcome::Failed(message.into()),
            exception: Some(exception),
            duration: None,
            release_after: None,
        }
    }
}

/// Worker for processing jobs from queue
pub struct Worker {
    queue: Arc<dyn Queue>,
    handlers: HashMap<String, JobHandler>,
    event_listener: Option<EventListener>,
    exception_store: Arc<dyn ExceptionStore>,
    concurrency: usize,
    attempt_limit: u32,
    timeout_limit: u64,
    queue_names: Vec<String>,
    poll_interval: Duration,
}

impl Worker {
    /// Create new worker
    pub fn new(queue: Arc<dyn Queue>) -> Self {
        Self {
            queue,
            handlers: HashMap::new(),
            event_listener: None,
            exception_store: crate::exception_store::default_store(),
            concurrency: 1,
            attempt_limit: u32::MAX,
            timeout_limit: u64::MAX,
            queue_names: vec!["default".to_string()],
            poll_interval: Duration::from_secs(1),
        }
    }

    /// Share exception limits and crash markers with other worker processes.
    pub fn with_exception_store(mut self, store: Arc<dyn ExceptionStore>) -> Self {
        self.exception_store = store;
        self
    }

    /// Set concurrency level
    pub fn concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// Limit total executions, including the first attempt. A worker cannot
    /// extend the job's own retry budget. Values below one allow one attempt.
    pub fn attempt_limit(mut self, attempts: u32) -> Self {
        self.attempt_limit = attempts.max(1);
        self
    }

    /// Cap each handler's timeout in whole seconds without extending its lease.
    pub fn timeout_limit(mut self, seconds: u64) -> Self {
        self.timeout_limit = seconds.max(1);
        self
    }

    /// Set queue names to process
    pub fn queues(mut self, queues: Vec<String>) -> Self {
        self.queue_names = queues;
        self
    }

    /// Set poll interval
    pub fn poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    /// Observe this worker's reservations with a synchronous callback.
    ///
    /// Later registrations replace the callback. Keep it short because it runs
    /// inline. Concurrent reservations may invoke it concurrently. An unwinding
    /// listener panic is caught at each call.
    ///
    /// For a given reservation, processing precedes the handler. Acknowledged
    /// completion or terminal failure is reported after the backend call. The
    /// exception event follows if applicable, and the attempted event is last.
    /// Dropping the worker future may interrupt the sequence.
    pub fn on_event(mut self, listener: impl Fn(&WorkerEvent) + Send + Sync + 'static) -> Self {
        self.event_listener = Some(Box::new(listener));
        self
    }

    /// Register a job handler
    pub fn handle<J: Job + 'static>(
        mut self,
        handler: impl Fn(J) -> JobHandlerFuture + Send + Sync + 'static,
    ) -> Self {
        let job_type = std::any::type_name::<J>();

        let handler_fn = Arc::new(move |data: Vec<u8>| -> JobHandlerFuture {
            let job: J = match serde_json::from_slice(&data) {
                Ok(j) => j,
                Err(e) => {
                    return Box::pin(async move {
                        Err(QueueError::DeserializationError(e.to_string()))
                    });
                }
            };

            handler(job)
        });

        self.handlers.insert(job_type.to_string(), handler_fn);
        self
    }

    /// Register a job type so the worker can execute its [`Job::handle`] directly.
    ///
    /// This is the ergonomic counterpart to [`Job::dispatch`]: you dispatch a
    /// job with `job.dispatch(&queue).await`, register its type on a worker with
    /// `Worker::new(queue).register::<MyJob>()`, and the worker deserializes the
    /// payload back into `MyJob` and runs `handle()` for real, in-process.
    pub fn register<J: Job + 'static>(mut self) -> Self {
        let key = std::any::type_name::<J>().to_string();

        let handler_fn = Arc::new(move |data: Vec<u8>| -> JobHandlerFuture {
            Box::pin(async move {
                let job: J = serde_json::from_slice(&data)
                    .map_err(|e| QueueError::DeserializationError(e.to_string()))?;
                job.handle().await
            })
        });

        self.handlers.insert(key, handler_fn);
        self
    }

    /// Process-local discard count when the configured queue discards dispatches.
    pub fn discarded_jobs(&self) -> Option<u64> {
        self.queue.discarded_jobs()
    }

    /// Process at most one ready job across the configured queues.
    ///
    /// Reserves the next available job (respecting delayed `execute_at`),
    /// executes its handler, and reports the outcome to the queue backend
    /// through its processing receipt. Returns `Ok(true)` if a job was processed,
    /// `Ok(false)` if every configured queue was empty (a safe no-op). An error
    /// reserving a job or recording its outcome is returned to the caller.
    pub async fn work_once(&self) -> QueueResult<bool> {
        self.work_once_outcome()
            .await
            .map(|outcome| outcome.is_some())
    }

    /// Process at most one ready job and return its acknowledged outcome.
    /// Returns `None` when no reservation was available. A failed acknowledgement
    /// is an error even when the handler ran successfully.
    pub async fn work_once_outcome(&self) -> QueueResult<Option<WorkOutcome>> {
        for queue_name in &self.queue_names {
            if let Some(reservation) = self.queue.reserve_job(queue_name).await? {
                return self.process_job(reservation).await.map(Some);
            }
        }
        Ok(None)
    }

    /// Poll at most one ready reservation while honoring each queue's operator state.
    pub async fn poll_controlled(
        &self,
        control: &dyn crate::WorkerControl,
    ) -> QueueResult<crate::QueuePoll> {
        let mut paused = false;
        for queue in &self.queue_names {
            match control.directive(queue).await? {
                crate::WorkerDirective::Run => {
                    if let Some(reservation) = self.queue.reserve_job(queue).await? {
                        return self
                            .process_job(reservation)
                            .await
                            .map(crate::QueuePoll::Attempt);
                    }
                }
                crate::WorkerDirective::Pause => paused = true,
                crate::WorkerDirective::Stop => return Ok(crate::QueuePoll::Stopped),
            }
        }
        Ok(if paused {
            crate::QueuePoll::Paused
        } else {
            crate::QueuePoll::Empty
        })
    }

    /// Process jobs until the backend fails. See [`Self::start_until`] for
    /// graceful shutdown.
    pub async fn start(self) -> QueueResult<()> {
        self.start_until(std::future::pending()).await
    }

    /// Stop taking new reservations on shutdown or the first worker error.
    ///
    /// A reservation already in flight, its handler and its acknowledgement
    /// are allowed to finish. Configure backend timeouts accordingly. Dropping
    /// this future aborts the pool instead of leaving detached consumers.
    pub async fn start_until(
        self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> QueueResult<()> {
        self.start_with_control(shutdown, None).await
    }

    /// Run the worker until shutdown, draining already reserved work.
    pub async fn run_until(
        self,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> QueueResult<()> {
        self.start_until(shutdown).await
    }

    /// Check operator admission before every reservation. Active work drains
    /// on shutdown, a stop directive, or an error reading the control store.
    pub async fn start_controlled_until(
        self,
        shutdown: impl std::future::Future<Output = ()>,
        control: Arc<dyn crate::WorkerControl>,
    ) -> QueueResult<()> {
        self.start_with_control(shutdown, Some(control)).await
    }

    async fn start_with_control(
        self,
        shutdown: impl std::future::Future<Output = ()>,
        control: Option<Arc<dyn crate::WorkerControl>>,
    ) -> QueueResult<()> {
        if self.concurrency == 0 || self.queue_names.is_empty() {
            return Err(QueueError::ConfigError(
                "At least one worker and one queue are required".into(),
            ));
        }

        let worker = Arc::new(self);
        let mut workers = JoinSet::new();
        let (stop, stopping) = watch::channel(false);
        let mut finished = tokio::select! {
            biased;
            () = shutdown => None,
            first = async {
                for _ in 0..worker.concurrency {
                    let worker = Arc::clone(&worker);
                    let stopping = stopping.clone();
                    let control = control.clone();
                    workers.spawn(async move { worker.run_loop(stopping, control).await });
                }
                workers.join_next().await
            } => first,
        };
        stop.send_replace(true);

        // Even if a task panicked, drain its siblings before returning the
        // first failure. Joining in spawn order could wait on a healthy worker
        // forever while a different worker had already failed.
        let mut result = Ok(());
        loop {
            if let Some(joined) = finished {
                let outcome =
                    joined.unwrap_or_else(|e| Err(QueueError::WorkerError(e.to_string())));
                result = result.and(outcome);
            }
            if workers.is_empty() {
                return result;
            }
            finished = workers.join_next().await;
        }
    }

    async fn run_loop(
        &self,
        mut stopping: watch::Receiver<bool>,
        control: Option<Arc<dyn crate::WorkerControl>>,
    ) -> QueueResult<()> {
        loop {
            let mut processed = false;
            for queue_name in &self.queue_names {
                if *stopping.borrow() {
                    return Ok(());
                }
                if let Some(control) = &control {
                    let directive = tokio::select! {
                        biased;
                        _ = stopping.changed() => return Ok(()),
                        directive = control.directive(queue_name) => directive?,
                    };
                    match directive {
                        crate::WorkerDirective::Run => {}
                        crate::WorkerDirective::Pause => continue,
                        crate::WorkerDirective::Stop => return Ok(()),
                    }
                }
                if let Some(reservation) = self.queue.reserve_job(queue_name).await? {
                    processed = true;
                    self.process_job(reservation).await?;
                }
            }

            if processed {
                // A busy in-memory queue can complete every operation without
                // yielding to the shutdown future on a current-thread runtime.
                tokio::task::yield_now().await;
            } else {
                tokio::select! {
                    _ = stopping.changed() => return Ok(()),
                    () = sleep(self.poll_interval) => {}
                }
            }
        }
    }

    async fn process_job(&self, reservation: JobReservation) -> QueueResult<WorkOutcome> {
        let trace_id = reservation.metadata().trace_id;
        let context = reservation.metadata().context.clone();
        let span = tracing::info_span!("queue.job", job_id = %reservation.metadata().id, trace_id = ?trace_id);
        // A retry is a new attempt, even if the same worker handles it.
        let attempt = rf_cache::with_memo_scope(self.run_reserved_job(reservation));
        rf_core::scope_trace_id(trace_id, rf_core::Context::resume(context, attempt))
            .instrument(span)
            .await
    }

    async fn run_reserved_job(&self, reservation: JobReservation) -> QueueResult<WorkOutcome> {
        let job = self
            .event_listener
            .as_ref()
            .map(|_| JobAttempt::new(&reservation));
        let Execution {
            outcome,
            exception,
            duration,
            release_after,
        } = self
            .execute_with_exception_budget(&reservation, job.as_ref())
            .await?;
        let disposition = match outcome {
            JobOutcome::Completed => WorkOutcome::Completed,
            JobOutcome::Failed(_) => WorkOutcome::Failed,
            JobOutcome::Retry(_) => WorkOutcome::Retried,
        };
        let job_id = reservation.metadata().id.clone();
        let result = match release_after {
            Some(delay) => self.queue.release_job(reservation, delay).await,
            None => self.queue.finish_job(reservation, outcome).await,
        }
        .inspect_err(|error| {
            tracing::error!(
                job_id,
                error_kind = error.category(),
                "Failed to record the queue outcome"
            );
        });
        if let Some(job) = &job {
            match (&result, disposition, exception, duration) {
                (Ok(()), WorkOutcome::Completed, _, Some(duration)) => {
                    self.emit(job, WorkerEventKind::JobProcessed { duration });
                }
                (Ok(()), WorkOutcome::Failed, Some(exception), _) => {
                    self.emit(job, WorkerEventKind::JobFailed { exception });
                }
                _ => {}
            }
            if let Some(exception) = exception {
                self.emit(job, WorkerEventKind::JobExceptionOccurred { exception });
            }
            self.emit(
                job,
                WorkerEventKind::JobAttempted {
                    duration,
                    exception,
                    disposition,
                    acknowledgement: result.as_ref().copied().map_err(QueueError::kind),
                },
            );
        }
        result.map(|()| disposition)
    }

    fn emit(&self, job: &JobAttempt, kind: WorkerEventKind) {
        if let Some(listener) = &self.event_listener {
            let event = WorkerEvent {
                job: job.clone(),
                kind,
            };
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| listener(&event))) {
                // A custom panic payload can also panic when dropped.
                if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
                    std::mem::forget(payload);
                }
                tracing::warn!("Queue worker event listener panicked");
            }
        }
    }

    async fn execute_with_exception_budget(
        &self,
        reservation: &JobReservation,
        job: Option<&JobAttempt>,
    ) -> QueueResult<Execution> {
        let metadata = reservation.metadata();
        let Some(limit) = metadata.max_exceptions.filter(|limit| *limit > 0) else {
            return Ok(self.execute_job(reservation, job).await);
        };
        let attempt = reservation.attempt_number();
        let job_id = metadata.dispatch_id.as_deref().unwrap_or(&metadata.id);
        let prior = self
            .exception_store
            .record(
                job_id,
                attempt,
                ExceptionTransition::Begin {
                    count_crashes: metadata.count_crashes_as_exceptions,
                },
            )
            .await?;
        let execution = if prior >= limit {
            Execution::rejected(
                JobException::ExceptionLimitExceeded,
                "job exception limit exceeded",
            )
        } else {
            self.execute_job(reservation, job).await
        };
        let caught = execution.duration.is_some() && execution.exception.is_some();
        let count = self
            .exception_store
            .record(
                job_id,
                attempt,
                ExceptionTransition::Finish { exception: caught },
            )
            .await?;

        let Execution {
            outcome,
            exception,
            duration,
            release_after,
        } = execution;
        let outcome = match outcome {
            JobOutcome::Retry(error) if count >= limit && release_after.is_none() => {
                JobOutcome::Failed(error)
            }
            outcome => outcome,
        };
        Ok(Execution {
            outcome,
            exception,
            duration,
            release_after,
        })
    }

    async fn execute_job(
        &self,
        reservation: &JobReservation,
        job: Option<&JobAttempt>,
    ) -> Execution {
        let attempt = reservation.attempt_number();
        let metadata = reservation.metadata();
        let attempt_limit = self
            .attempt_limit
            .min(metadata.max_attempts.unwrap_or(u32::MAX));
        if metadata
            .retry_until
            .is_some_and(|at| time::OffsetDateTime::now_utc() > at)
        {
            return Execution::rejected(
                JobException::RetryDeadlineExceeded,
                "job retry deadline expired",
            );
        }
        if attempt > attempt_limit {
            return Execution::rejected(
                JobException::AttemptLimitExceeded,
                "worker attempt limit exceeded",
            );
        }
        let job_id = metadata.id.clone();
        let job_type = metadata.job_type.clone();

        tracing::info!(
            job_id = %job_id,
            job_type = %job_type,
            attempt,
            "Processing job"
        );

        // Route to a handler by the concrete Rust type key (handler_key), which is
        // how handlers are registered. Fall back to the user-facing job_type for
        // payloads serialized before handler_key existed.
        let lookup_key = if metadata.handler_key.is_empty() {
            job_type.as_str()
        } else {
            metadata.handler_key.as_str()
        };
        let handler = match self.handlers.get(lookup_key) {
            Some(h) => h,
            None => {
                tracing::error!(job_type = %job_type, "No handler registered for job type");
                return Execution::rejected(JobException::MissingHandler, "No handler registered");
            }
        };

        if let Some(job) = job {
            self.emit(job, WorkerEventKind::JobProcessing);
        }
        let start = std::time::Instant::now();
        let timeout_secs = metadata.timeout_secs.max(1).min(self.timeout_limit);
        // A custom handler may panic while constructing its future.
        let handler_future =
            AssertUnwindSafe(async { handler(metadata.data.clone()).await }).catch_unwind();
        let (result, exception, timed_out) =
            match tokio::time::timeout(Duration::from_secs(timeout_secs), handler_future).await {
                Ok(Ok(result)) => {
                    let exception = result
                        .as_ref()
                        .err()
                        .map(|error| JobException::Error(error.kind()));
                    (result, exception, false)
                }
                Ok(Err(panic)) => (
                    Err(QueueError::JobFailed(format!(
                        "job panicked: {}",
                        panic_message(panic)
                    ))),
                    Some(JobException::Panic),
                    false,
                ),
                Err(_) => (
                    Err(QueueError::Timeout(timeout_secs)),
                    Some(JobException::Error(crate::QueueErrorKind::Timeout)),
                    true,
                ),
            };
        let duration = start.elapsed();
        let can_retry = attempt < attempt_limit
            && metadata.can_retry()
            && metadata
                .retry_until
                .is_none_or(|at| time::OffsetDateTime::now_utc() < at);
        if let Err(QueueError::Released(delay)) = result {
            return if can_retry {
                Execution {
                    outcome: JobOutcome::Retry(String::new()),
                    exception: None,
                    duration: Some(duration),
                    release_after: Some(delay),
                }
            } else {
                Execution::rejected(
                    JobException::AttemptLimitExceeded,
                    "job exhausted its retry budget",
                )
            };
        }

        if metadata.delete_when_missing_models && matches!(result, Err(QueueError::MissingModel)) {
            return Execution {
                outcome: JobOutcome::Completed,
                exception: None,
                duration: Some(duration),
                release_after: None,
            };
        }
        let outcome = match result {
            Ok(_) => {
                tracing::info!(
                    job_id = %job_id,
                    duration_ms = duration.as_millis(),
                    "Job completed successfully"
                );
                JobOutcome::Completed
            }
            Err(e) => {
                let error_msg = e.to_string();
                // A deserialization failure is deterministic: the exact same
                // bytes will never decode, so retrying only burns `max_retries`
                // on an unrecoverable error. Dead-letter it immediately instead.
                let non_retryable = matches!(
                    e,
                    QueueError::DeserializationError(_)
                        | QueueError::PermanentFailure(_)
                        | QueueError::MissingModel
                ) || (metadata.fail_on_timeout && timed_out);
                tracing::error!(
                    job_id = %job_id,
                    error_kind = e.category(),
                    attempt,
                    "Job failed"
                );

                if !non_retryable && can_retry {
                    tracing::info!(
                        job_id = %job_id,
                        attempt = attempt + 1,
                        max_retries = metadata.max_retries,
                        "Retrying job"
                    );
                    JobOutcome::Retry(error_msg)
                } else {
                    tracing::error!(job_id = %job_id, "Job failed permanently");
                    JobOutcome::Failed(error_msg)
                }
            }
        };
        Execution {
            outcome,
            exception,
            duration: Some(duration),
            release_after: None,
        }
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::job::Job;
    use crate::memory::MemoryQueue;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // A process-wide side-effect sink so the test can prove the worker actually
    // executed the job body (not merely dequeued it).
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    static LAST_PAYLOAD: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

    #[derive(Serialize, Deserialize, Clone)]
    struct TestJob {
        message: String,
        should_fail: bool,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self) -> Result<(), QueueError> {
            if self.should_fail {
                Err(QueueError::JobFailed("Intentional failure".to_string()))
            } else {
                COUNTER.fetch_add(1, Ordering::SeqCst);
                *LAST_PAYLOAD.lock().unwrap() = self.message.clone();
                Ok(())
            }
        }

        fn job_type(&self) -> &'static str {
            "test_job"
        }

        fn max_retries(&self) -> u32 {
            2
        }
    }

    #[tokio::test]
    async fn controlled_poll_can_skip_one_queue_and_process_another() {
        use crate::{JobMetadata, QueuePoll, WorkerControl, WorkerDirective};
        use std::sync::atomic::AtomicBool;

        struct Operator {
            paused: AtomicBool,
            stopped: AtomicBool,
        }

        #[async_trait]
        impl WorkerControl for Operator {
            async fn directive(&self, queue: &str) -> QueueResult<WorkerDirective> {
                if self.stopped.load(Ordering::Relaxed) {
                    return Ok(WorkerDirective::Stop);
                }
                if queue == "paused" && self.paused.load(Ordering::Relaxed) {
                    return Ok(WorkerDirective::Pause);
                }
                Ok(WorkerDirective::Run)
            }
        }

        let queue = Arc::new(MemoryQueue::new());
        for name in ["paused", "available"] {
            let mut metadata = JobMetadata::new(&TestJob {
                message: name.into(),
                should_fail: false,
            })
            .unwrap();
            metadata.queue = name.into();
            queue.push(metadata).await.unwrap();
        }
        let operator = Operator {
            paused: AtomicBool::new(true),
            stopped: AtomicBool::new(false),
        };
        let worker = Worker::new(queue.clone())
            .queues(vec!["paused".into(), "available".into()])
            .handle::<TestJob>(|_| Box::pin(async { Ok(()) }));

        assert_eq!(
            worker.poll_controlled(&operator).await.unwrap(),
            QueuePoll::Attempt(WorkOutcome::Completed)
        );
        assert_eq!(queue.size("paused").await.unwrap(), 1);
        assert_eq!(queue.size("available").await.unwrap(), 0);
        assert_eq!(
            worker.poll_controlled(&operator).await.unwrap(),
            QueuePoll::Paused
        );
        operator.paused.store(false, Ordering::Relaxed);
        assert_eq!(
            worker.poll_controlled(&operator).await.unwrap(),
            QueuePoll::Attempt(WorkOutcome::Completed)
        );
        assert_eq!(
            worker.poll_controlled(&operator).await.unwrap(),
            QueuePoll::Empty
        );
        operator.stopped.store(true, Ordering::Relaxed);
        assert_eq!(
            worker.poll_controlled(&operator).await.unwrap(),
            QueuePoll::Stopped
        );
    }

    #[tokio::test]
    async fn synchronous_handler_panic_retries_with_the_original_trace() {
        let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
        let trace_id = uuid::Uuid::new_v4();
        let task = TestJob {
            message: "recover".to_owned(),
            should_fail: false,
        };
        rf_core::scope_trace_id(Some(trace_id), task.dispatch(&queue))
            .await
            .unwrap();
        let attempts = Arc::new(AtomicUsize::new(0));
        let observed = attempts.clone();
        let worker = Worker::new(queue.clone()).handle::<TestJob>(move |job| {
            assert_eq!(rf_core::current_trace_id(), Some(trace_id));
            if observed.fetch_add(1, Ordering::SeqCst) == 0 {
                panic!("failure before constructing the future");
            }
            Box::pin(async move {
                assert_eq!(job.message, "recover");
                assert_eq!(rf_core::current_trace_id(), Some(trace_id));
                Ok(())
            })
        });
        assert!(worker.work_once().await.unwrap());
        assert!(rf_core::current_trace_id().is_none());
        assert_eq!(queue.size("default").await.unwrap(), 1);
        assert!(worker.work_once().await.unwrap());
        assert!(!worker.work_once().await.unwrap());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(queue.failed().await.unwrap().is_empty());
        assert!(rf_core::current_trace_id().is_none());
    }

    // Only this test executes TestJob::handle with the process-global sinks.
    #[tokio::test]
    async fn test_worker_executes_jobs_fifo_and_empty_is_noop() {
        COUNTER.store(0, Ordering::SeqCst);
        let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
        let worker = Worker::new(Arc::clone(&queue)).register::<TestJob>();

        // Empty queue -> safe no-op, no side effect.
        assert!(!worker.work_once().await.unwrap(), "empty queue is a no-op");
        assert_eq!(COUNTER.load(Ordering::SeqCst), 0);

        // Dispatch three jobs and prove FIFO execution of handle() with payload.
        for msg in ["first", "second", "third"] {
            TestJob {
                message: msg.to_string(),
                should_fail: false,
            }
            .dispatch(&queue)
            .await
            .unwrap();
        }

        assert!(worker.work_once().await.unwrap());
        assert_eq!(&*LAST_PAYLOAD.lock().unwrap(), "first");
        assert_eq!(COUNTER.load(Ordering::SeqCst), 1);

        assert!(worker.work_once().await.unwrap());
        assert_eq!(&*LAST_PAYLOAD.lock().unwrap(), "second");

        assert!(worker.work_once().await.unwrap());
        assert_eq!(&*LAST_PAYLOAD.lock().unwrap(), "third");

        // Drained -> no-op again; handle() ran exactly three times total.
        assert!(!worker.work_once().await.unwrap());
        assert_eq!(COUNTER.load(Ordering::SeqCst), 3);
    }
}
