//! Asynchronous job dispatch for controllers.
use rf_core::{AppError, AppResult};
use rf_queue::{CommitDispatch, Job, Jobs as QueueJobs, JobsFake, Queue, QueueResult};
use std::{sync::Arc, time::Duration};

/// Dispatch to the same queue as [`QueueJobs`] on the caller's async runtime.
/// Synchronous dispatch remains available through [`crate::QueueJobs`].
pub struct Jobs;

impl Jobs {
    /// Set the process-wide driver at startup, before requests and workers run.
    pub fn set_queue(queue: Arc<dyn Queue>) {
        QueueJobs::set_queue(queue);
    }

    /// Select a verified SQS endpoint using the configured AWS credentials.
    #[cfg(feature = "queue-sqs")]
    pub async fn configure_sqs(queue_url: impl Into<String>) -> AppResult<()> {
        let queue = rf_queue::SqsQueue::new(queue_url.into())
            .await
            .map_err(dispatch_error)?;
        Self::set_queue(Arc::new(queue));
        Ok(())
    }

    /// Select a private SQS endpoint using the supplied CA bundle.
    #[cfg(feature = "queue-sqs")]
    pub async fn configure_sqs_with_private_roots(
        queue_url: impl Into<String>,
        pem: &[u8],
    ) -> AppResult<()> {
        let queue = rf_queue::SqsQueue::with_private_roots(queue_url.into(), pem)
            .await
            .map_err(dispatch_error)?;
        Self::set_queue(Arc::new(queue));
        Ok(())
    }

    /// Get the configured default driver for a worker or an explicit operation.
    pub fn queue() -> Arc<dyn Queue> {
        QueueJobs::queue()
    }

    pub fn fake() -> JobsFake {
        QueueJobs::fake()
    }

    pub fn register_connection(name: impl Into<String>, queue: Arc<dyn Queue>) -> QueueResult<()> {
        QueueJobs::register_connection(name, queue)
    }

    pub fn connection(name: &str) -> QueueResult<Arc<dyn Queue>> {
        QueueJobs::connection(name)
    }

    pub fn route<J: Job>(queue: impl Into<String>) -> QueueResult<()> {
        QueueJobs::route::<J>(queue)
    }

    pub fn route_to<J: Job>(
        queue: impl Into<String>,
        connection: impl Into<String>,
    ) -> QueueResult<()> {
        QueueJobs::route_to::<J>(queue, connection)
    }

    pub fn route_connection<J: Job>(connection: impl Into<String>) -> QueueResult<()> {
        QueueJobs::route_connection::<J>(connection)
    }

    pub fn route_group(
        group: &str,
        queue: Option<&str>,
        connection: Option<&str>,
    ) -> QueueResult<()> {
        QueueJobs::route_group(group, queue, connection)
    }

    pub fn forward(from: &str, to: Option<&str>, connection: Option<&str>) -> QueueResult<()> {
        QueueJobs::forward(from, to, connection)
    }

    pub async fn pending_size(queue: &str) -> QueueResult<usize> {
        QueueJobs::pending_size(queue).await
    }

    pub async fn delayed_size(queue: &str) -> QueueResult<usize> {
        QueueJobs::delayed_size(queue).await
    }

    pub async fn reserved_size(queue: &str) -> QueueResult<usize> {
        QueueJobs::reserved_size(queue).await
    }

    pub async fn creation_time_of_oldest_pending_job(
        queue: &str,
    ) -> QueueResult<Option<time::OffsetDateTime>> {
        QueueJobs::creation_time_of_oldest_pending_job(queue).await
    }

    /// Enqueue using the job's route and return the driver's job ID.
    pub async fn dispatch<J: Job>(job: J) -> AppResult<String> {
        Self::dispatch_async(job).await.map_err(dispatch_error)
    }

    /// Enqueue work that becomes eligible after the given delay.
    pub async fn dispatch_later<J: Job>(job: J, delay: Duration) -> AppResult<String> {
        Self::dispatch_later_async(job, delay)
            .await
            .map_err(dispatch_error)
    }

    pub async fn dispatch_async<J: Job>(job: J) -> QueueResult<String> {
        QueueJobs::dispatch_async(job).await
    }

    pub async fn dispatch_later_async<J: Job>(job: J, delay: Duration) -> QueueResult<String> {
        QueueJobs::dispatch_later_async(job, delay).await
    }

    pub async fn enqueue<J: Job>(
        job: J,
        queue: Option<&str>,
        delay: Duration,
    ) -> QueueResult<String> {
        QueueJobs::enqueue(job, queue, delay).await
    }

    pub async fn dispatch_on<J: Job>(job: J, connection: &str, queue: &str) -> AppResult<String> {
        QueueJobs::enqueue_on(job, connection, queue, None)
            .await
            .map_err(dispatch_error)
    }

    pub async fn dispatch_later_on<J: Job>(
        job: J,
        delay: Duration,
        connection: &str,
        queue: &str,
    ) -> AppResult<String> {
        QueueJobs::enqueue_on(job, connection, queue, Some(delay))
            .await
            .map_err(dispatch_error)
    }

    pub fn dispatch_after_commit<J: Job>(job: J) -> QueueResult<CommitDispatch> {
        QueueJobs::dispatch_after_commit(job)
    }

    #[cfg(feature = "queue-database")]
    pub fn dispatch_in_transaction<J: Job>(job: J) -> QueueResult<String> {
        QueueJobs::dispatch_in_transaction(job)
    }

    pub fn dispatch_after_response<J: Job + 'static>(job: J) -> QueueResult<String> {
        QueueJobs::dispatch_after_response(job)
    }
}

fn dispatch_error(error: rf_queue::QueueError) -> AppError {
    tracing::debug!(kind = ?error.kind(), "Queue operation failed");
    AppError::from("Queue operation failed".to_owned())
}
