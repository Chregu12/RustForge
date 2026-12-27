//! Failover queue backend driver
//!
//! Provides automatic failover between primary and backup queue backends.

use crate::{JobMetadata, JobReservation, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

/// Failover queue driver
///
/// Automatically switches to the backup on primary failure. An empty primary
/// also polls the backup so jobs dispatched during downtime remain consumable
/// after recovery. Workers keep each backend's receipt and logical job ID.
///
/// For the legacy metadata API, pass the opaque ID returned by `reserve` to
/// `complete`, `fail` or `retry`. An unscoped ID cannot identify the owner.
/// A write timeout can leave a copy on each backend. Use idempotent handlers.
pub struct FailoverQueue {
    primary: Arc<dyn Queue>,
    fallback: Arc<dyn Queue>,
    timeout_duration: Duration,
}

impl FailoverQueue {
    /// Create a new failover queue
    ///
    /// # Arguments
    ///
    /// * `primary` - Primary queue backend
    /// * `fallback` - Fallback queue backend (used when primary fails)
    /// * `timeout_duration` - Timeout for primary queue operations
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_queue::{MemoryQueue, drivers::failover::FailoverQueue};
    /// use std::sync::Arc;
    /// use std::time::Duration;
    ///
    /// let primary = Arc::new(MemoryQueue::new());
    /// let fallback = Arc::new(MemoryQueue::new());
    ///
    /// let failover = FailoverQueue::new(
    ///     primary as Arc<dyn rf_queue::Queue>,
    ///     fallback as Arc<dyn rf_queue::Queue>,
    ///     Duration::from_secs(5)
    /// );
    /// ```
    pub fn new(
        primary: Arc<dyn Queue>,
        fallback: Arc<dyn Queue>,
        timeout_duration: Duration,
    ) -> Self {
        Self {
            primary,
            fallback,
            timeout_duration,
        }
    }

    /// Create with default timeout (5 seconds)
    pub fn with_default_timeout(primary: Arc<dyn Queue>, fallback: Arc<dyn Queue>) -> Self {
        Self::new(primary, fallback, Duration::from_secs(5))
    }

    fn owner<'a>(&self, id: &'a str) -> QueueResult<(&dyn Queue, &'a str)> {
        match id.split_once(':') {
            Some(("primary", raw)) if !raw.is_empty() => Ok((self.primary.as_ref(), raw)),
            Some(("fallback", raw)) if !raw.is_empty() => Ok((self.fallback.as_ref(), raw)),
            _ => Err(QueueError::JobNotFound(
                "Missing failover reservation ID".into(),
            )),
        }
    }

    async fn next<T>(
        &self,
        primary: impl std::future::Future<Output = QueueResult<Option<T>>>,
        fallback: impl std::future::Future<Output = QueueResult<Option<T>>>,
    ) -> QueueResult<Option<T>> {
        match timeout(self.timeout_duration, primary).await {
            Ok(Ok(Some(job))) => return Ok(Some(job)),
            Ok(Ok(None)) => {}
            Ok(Err(error)) => tracing::warn!(
                error_kind = error.category(),
                "Primary reservation failed, polling fallback"
            ),
            Err(_) => tracing::warn!("Primary reservation timed out, polling fallback"),
        }
        fallback.await
    }

    /// Try primary operation with timeout, fallback on failure
    async fn try_with_fallback<F, T>(
        &self,
        primary_op: F,
        fallback_op: F,
        reject_config_error: bool,
    ) -> QueueResult<T>
    where
        F: std::future::Future<Output = QueueResult<T>>,
    {
        match timeout(self.timeout_duration, primary_op).await {
            Ok(Ok(result)) => {
                tracing::debug!("Primary queue operation succeeded");
                Ok(result)
            }
            Ok(Err(error @ QueueError::ConfigError(_))) if reject_config_error => Err(error),
            Ok(Err(e)) => {
                tracing::warn!(
                    error_kind = e.category(),
                    "Primary queue failed, using fallback"
                );
                fallback_op.await
            }
            Err(_) => {
                tracing::warn!("Primary queue timeout, using fallback");
                fallback_op.await
            }
        }
    }
}

#[async_trait]
impl Queue for FailoverQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        if self.primary.discarded_jobs().is_some() || self.fallback.discarded_jobs().is_some() {
            return Err(QueueError::ConfigError(
                "A discard-only queue cannot be used in a failover connection".into(),
            ));
        }
        metadata.require_unrestricted_enqueue()?;
        let metadata_clone = metadata.clone();
        let explicit_backoff = !metadata.backoff_secs.is_empty();
        self.try_with_fallback(
            self.primary.push(metadata),
            self.fallback.push(metadata_clone),
            explicit_backoff,
        )
        .await
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        async fn reserve_from(
            backend: &dyn Queue,
            prefix: &str,
            queue: &str,
        ) -> QueueResult<Option<JobMetadata>> {
            let mut job = backend.reserve(queue).await?;
            if let Some(job) = &mut job {
                job.id = format!("{prefix}:{}", job.id);
            }
            Ok(job)
        }
        self.next(
            reserve_from(self.primary.as_ref(), "primary", queue),
            reserve_from(self.fallback.as_ref(), "fallback", queue),
        )
        .await
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        async fn reserve_from(
            backend: &Arc<dyn Queue>,
            queue: &str,
        ) -> QueueResult<Option<JobReservation>> {
            let mut reservation = backend.reserve_job(queue).await?;
            if let Some(reservation) = &mut reservation {
                // A receipt-less backend also owns its own IDs. Completing
                // both drivers could delete an unrelated row with the same ID.
                if reservation.backend.is_none() {
                    reservation.backend = Some(Arc::clone(backend));
                }
            }
            Ok(reservation)
        }

        self.next(
            reserve_from(&self.primary, queue),
            reserve_from(&self.fallback, queue),
        )
        .await
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let (owner, raw) = self.owner(job_id)?;
        owner.complete(raw).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let (owner, raw) = self.owner(job_id)?;
        owner.fail(raw, error).await
    }

    async fn retry(&self, mut metadata: JobMetadata) -> QueueResult<()> {
        let (owner, raw) = self.owner(&metadata.id)?;
        metadata.id = raw.to_owned();
        owner.retry(metadata).await
    }

    async fn failed(&self) -> QueueResult<Vec<JobMetadata>> {
        let (primary, fallback) = tokio::join!(self.primary.failed(), self.fallback.failed());
        let mut jobs = Vec::new();
        for (prefix, failures) in [("primary", primary?), ("fallback", fallback?)] {
            for mut job in failures {
                job.id = format!("{prefix}:{}", job.id);
                jobs.push(job);
            }
        }
        Ok(jobs)
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let (primary, fallback) = tokio::join!(self.primary.size(queue), self.fallback.size(queue));
        Ok(primary?.saturating_add(fallback?))
    }

    async fn pending_size(&self, queue: &str) -> QueueResult<usize> {
        let (primary, fallback) = tokio::join!(
            self.primary.pending_size(queue),
            self.fallback.pending_size(queue)
        );
        Ok(primary?.saturating_add(fallback?))
    }

    async fn delayed_size(&self, queue: &str) -> QueueResult<usize> {
        let (primary, fallback) = tokio::join!(
            self.primary.delayed_size(queue),
            self.fallback.delayed_size(queue)
        );
        Ok(primary?.saturating_add(fallback?))
    }

    async fn reserved_size(&self, queue: &str) -> QueueResult<usize> {
        let (primary, fallback) = tokio::join!(
            self.primary.reserved_size(queue),
            self.fallback.reserved_size(queue)
        );
        Ok(primary?.saturating_add(fallback?))
    }

    async fn creation_time_of_oldest_pending_job(
        &self,
        queue: &str,
    ) -> QueueResult<Option<chrono::DateTime<chrono::Utc>>> {
        let (primary, fallback) = tokio::join!(
            self.primary.creation_time_of_oldest_pending_job(queue),
            self.fallback.creation_time_of_oldest_pending_job(queue)
        );
        Ok(primary?.into_iter().chain(fallback?).min())
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        let (primary, fallback) =
            tokio::join!(self.primary.clear(queue), self.fallback.clear(queue));
        primary?;
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Job, MemoryQueue};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize, Clone)]
    struct TestJob {
        data: String,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self) -> Result<(), QueueError> {
            Ok(())
        }

        fn job_type(&self) -> &'static str {
            "test_job"
        }
    }

    #[tokio::test]
    async fn test_failover_queue_basic_operations() {
        let primary = Arc::new(MemoryQueue::new());
        let fallback = Arc::new(MemoryQueue::new());

        let failover = FailoverQueue::new(
            primary.clone() as Arc<dyn Queue>,
            fallback.clone() as Arc<dyn Queue>,
            Duration::from_secs(5),
        );

        let job = TestJob {
            data: "test".to_string(),
        };
        let metadata = JobMetadata::new(&job).unwrap();

        // Push job (should use primary)
        let job_id = failover.push(metadata).await.unwrap();
        assert!(!job_id.is_empty());

        // Verify in primary queue
        let size = primary.size("default").await.unwrap();
        assert_eq!(size, 1);

        // Reserve job
        let reserved = failover.reserve("default").await.unwrap();
        assert!(reserved.is_some());

        // Complete job
        if let Some(meta) = reserved {
            failover.complete(&meta.id).await.unwrap();
        }

        // Verify queue is empty
        let size = failover.size("default").await.unwrap();
        assert_eq!(size, 0);
    }

    #[tokio::test]
    async fn recovered_primary_does_not_strand_or_acknowledge_fallback_work() {
        use crate::JobOutcome;
        let primary = Arc::new(MemoryQueue::new());
        let fallback = Arc::new(MemoryQueue::new());
        let queue = FailoverQueue::with_default_timeout(primary.clone(), fallback.clone());

        let metadata = JobMetadata::new(&TestJob {
            data: "sample".into(),
        })
        .unwrap();
        let original = metadata.id.clone();
        // Independently allocated IDs can collide, for example two row IDs of 1.
        primary.push(metadata.clone()).await.unwrap();
        fallback.push(metadata).await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 2);
        let first = queue.reserve("default").await.unwrap().unwrap();
        let second = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(second.metadata().id, original);
        assert!(queue.complete(&original).await.is_err());
        queue.complete(&first.id).await.unwrap();
        queue
            .finish_job(second, JobOutcome::Failed("disk".into()))
            .await
            .unwrap();
        assert!(primary.failed().await.unwrap().is_empty());
        let failed = fallback.failed().await.unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].deserialize::<TestJob>().unwrap().data, "sample");
        assert_eq!(queue.failed().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn legacy_retries_and_failure_stay_on_the_backend_that_reserved_the_job() {
        let primary = Arc::new(MemoryQueue::new());
        let fallback = Arc::new(MemoryQueue::new());
        let queue = FailoverQueue::with_default_timeout(primary.clone(), fallback.clone());
        fallback
            .push(
                JobMetadata::new(&TestJob {
                    data: "retry".into(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let reservation = queue.reserve("default").await.unwrap().unwrap();
        queue.retry(reservation).await.unwrap();
        assert_eq!(primary.size("default").await.unwrap(), 0);
        assert_eq!(fallback.size("default").await.unwrap(), 1);
        let retried = queue.reserve("default").await.unwrap().unwrap();
        queue.fail(&retried.id, "stopped").await.unwrap();
        assert!(primary.failed().await.unwrap().is_empty());
        assert_eq!(fallback.failed().await.unwrap().len(), 1);
    }
}
