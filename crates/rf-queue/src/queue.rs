//! Queue trait and implementations

use crate::error::QueueResult;
use crate::job::JobMetadata;
use async_trait::async_trait;
use std::sync::Arc;

/// A claimed job and the backend's receipt for this processing attempt.
#[derive(Clone)]
pub struct JobReservation {
    pub(crate) metadata: JobMetadata,
    pub(crate) attempt_number: u32,
    #[cfg(any(feature = "database", feature = "redis-backend", feature = "sqs"))]
    pub(crate) receipt: Option<Vec<u8>>,
    pub(crate) backend: Option<Arc<dyn Queue>>,
    #[cfg(feature = "beanstalkd")]
    pub(crate) beanstalkd_delivery: Option<Arc<crate::drivers::beanstalkd::Delivery>>,
}

impl JobReservation {
    /// Build a reservation for a backend that increments its counter on claim.
    /// This leaves the metadata counter untouched and identifies the current attempt.
    pub fn at_attempt(metadata: JobMetadata, attempt_number: u32) -> Self {
        Self {
            attempt_number: attempt_number.max(1),
            ..Self::from(metadata)
        }
    }

    /// The reserved job's metadata.
    pub fn metadata(&self) -> &JobMetadata {
        &self.metadata
    }

    /// One-based execution number, independent of when a driver updates its
    /// persistent retry counter.
    pub fn attempt_number(&self) -> u32 {
        self.attempt_number
    }
}

impl From<JobMetadata> for JobReservation {
    fn from(metadata: JobMetadata) -> Self {
        Self {
            attempt_number: metadata.attempts.saturating_add(1),
            metadata,
            #[cfg(any(feature = "database", feature = "redis-backend", feature = "sqs"))]
            receipt: None,
            backend: None,
            #[cfg(feature = "beanstalkd")]
            beanstalkd_delivery: None,
        }
    }
}

/// The outcome to record for a particular reservation.
pub enum JobOutcome {
    /// The job finished successfully.
    Completed,
    /// The job failed permanently with this error.
    Failed(String),
    /// The job should be retried after this error.
    Retry(String),
}

impl JobOutcome {
    pub(crate) async fn apply(
        self,
        queue: &(impl Queue + ?Sized),
        mut metadata: JobMetadata,
    ) -> QueueResult<()> {
        match self {
            Self::Completed => queue.complete(&metadata.id).await,
            Self::Failed(error) => queue.fail(&metadata.id, &error).await,
            Self::Retry(error) => {
                if metadata.release_after.is_none() {
                    metadata.mark_error(error);
                }
                queue.retry(metadata).await
            }
        }
    }
}

/// Queue backend trait
#[async_trait]
pub trait Queue: Send + Sync {
    /// Process-local dispatch count when the backend intentionally discards jobs.
    fn discarded_jobs(&self) -> Option<u64> {
        None
    }

    /// Push a job to the queue
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String>;

    /// Reserve the next job for processing
    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>>;

    /// Reserve the next job and retain its receipt for `finish_job`.
    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        self.reserve(queue)
            .await
            .map(|job| job.map(JobReservation::from))
    }

    /// Record the outcome for this reservation.
    async fn finish_job(
        &self,
        mut reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        if let Some(backend) = reservation.backend.take() {
            return backend.finish_job(reservation, outcome).await;
        }
        outcome.apply(self, reservation.metadata).await
    }

    /// Reschedule this receipt with a one-off delay without recording an error.
    async fn release_job(
        &self,
        mut reservation: JobReservation,
        delay: std::time::Duration,
    ) -> QueueResult<()> {
        reservation.metadata.release_after = Some(delay);
        self.finish_job(reservation, JobOutcome::Retry(String::new()))
            .await
    }

    /// Mark a job as completed
    async fn complete(&self, job_id: &str) -> QueueResult<()>;

    /// Mark a job as failed
    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()>;

    /// Retry a failed job.
    ///
    /// Apply a configured [`JobMetadata::retry_backoff`] using the failed
    /// processing attempt's one-based number. An absent policy keeps the
    /// driver's default. Report an unsupported delay before releasing the job.
    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()>;

    /// List the jobs that have permanently failed (a dead-letter view).
    ///
    /// A "permanently failed" job is one that exhausted its retries or was
    /// dead-lettered immediately (e.g. a non-retryable deserialization error).
    /// Backends that do not track failed jobs return an empty list; the
    /// in-memory backend records every such job so callers can observe and
    /// inspect them. The returned `Vec`'s length doubles as the failed count.
    async fn failed(&self) -> QueueResult<Vec<JobMetadata>> {
        Ok(Vec::new())
    }

    /// Get job count for a queue
    async fn size(&self, queue: &str) -> QueueResult<usize>;

    /// Jobs currently in the ready queue, excluding delayed and reserved jobs.
    async fn pending_size(&self, _queue: &str) -> QueueResult<usize> {
        Err(crate::QueueError::ConfigError(
            "Queue driver does not support pending_size".into(),
        ))
    }

    /// Jobs held for delayed delivery.
    async fn delayed_size(&self, _queue: &str) -> QueueResult<usize> {
        Err(crate::QueueError::ConfigError(
            "Queue driver does not support delayed_size".into(),
        ))
    }

    /// Jobs currently held by workers, including unrecovered leases.
    async fn reserved_size(&self, _queue: &str) -> QueueResult<usize> {
        Err(crate::QueueError::ConfigError(
            "Queue driver does not support reserved_size".into(),
        ))
    }

    /// Creation time of the oldest ready job. Empty queues return None.
    async fn creation_time_of_oldest_pending_job(
        &self,
        _queue: &str,
    ) -> QueueResult<Option<time::OffsetDateTime>> {
        Err(crate::QueueError::ConfigError(
            "Queue driver does not support creation_time_of_oldest_pending_job".into(),
        ))
    }

    /// Clear a queue
    async fn clear(&self, queue: &str) -> QueueResult<()>;
}
