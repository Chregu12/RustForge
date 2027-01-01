//! Asynchronous job dispatch for controllers.
use rf_core::{AppError, AppResult};
use rf_queue::{Job, Jobs as QueueJobs, Queue};
use std::{sync::Arc, time::Duration};

/// Dispatch to the same queue as [`rf_queue::Jobs`], without blocking the
/// calling thread. Use `?` inside a controller or `.await?` in plain async Rust.
/// Queue failures become internal errors in `AppResult`. For typed queue errors,
/// use [`rf_queue::Jobs::dispatch_async`] directly.
pub struct Jobs;

#[rf_macros::script_facade]
impl Jobs {
    /// Set the process-wide driver at startup, before requests and workers run.
    pub fn set_queue(queue: Arc<dyn Queue>) {
        QueueJobs::set_queue(queue);
    }

    /// Select one standard SQS queue at startup, using the AWS SDK's region
    /// and credentials. Both producers and workers need the same URL.
    #[cfg(feature = "sqs-queue")]
    pub async fn configure_sqs(queue_url: impl Into<String>) -> AppResult<()> {
        let queue = rf_queue::SqsQueue::new(queue_url.into())
            .await
            .map_err(|error| AppError::from(error.to_string()))?;
        Self::set_queue(Arc::new(queue));
        Ok(())
    }

    /// Get the configured driver, initially an in-memory queue.
    pub fn queue() -> Arc<dyn Queue> {
        QueueJobs::queue()
    }

    /// Enqueue work and return the driver's job ID. A worker must run separately.
    pub async fn dispatch<J: Job>(job: J) -> AppResult<String> {
        QueueJobs::dispatch_async(job)
            .await
            .map_err(|error| AppError::from(error.to_string()))
    }

    /// Enqueue work that becomes eligible after the given delay.
    pub async fn dispatch_later<J: Job>(job: J, delay: Duration) -> AppResult<String> {
        QueueJobs::dispatch_later_async(job, delay)
            .await
            .map_err(|error| AppError::from(error.to_string()))
    }
}
