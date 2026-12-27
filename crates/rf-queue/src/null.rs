//! An explicitly selected queue backend that discards dispatches.

use crate::{JobMetadata, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use std::sync::atomic::{AtomicU64, Ordering};

/// A queue that intentionally discards every dispatch, including delayed jobs.
pub struct NullQueue {
    discarded: AtomicU64,
}

impl NullQueue {
    /// Select a discard-only queue. Nothing sent to it will be stored or run.
    pub fn discard_jobs() -> Self {
        Self {
            discarded: AtomicU64::new(0),
        }
    }
}

#[async_trait]
impl Queue for NullQueue {
    async fn push(&self, job: JobMetadata) -> QueueResult<String> {
        let _ = self
            .discarded
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(1))
            });
        Ok(job.id)
    }

    fn discarded_jobs(&self) -> Option<u64> {
        Some(self.discarded.load(Ordering::Relaxed))
    }

    async fn reserve(&self, _: &str) -> QueueResult<Option<JobMetadata>> {
        Ok(None)
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        Err(QueueError::JobNotFound(job_id.to_owned()))
    }

    async fn fail(&self, job_id: &str, _: &str) -> QueueResult<()> {
        Err(QueueError::JobNotFound(job_id.to_owned()))
    }

    async fn retry(&self, job: JobMetadata) -> QueueResult<()> {
        Err(QueueError::JobNotFound(job.id))
    }

    async fn size(&self, _: &str) -> QueueResult<usize> {
        Ok(0)
    }

    async fn pending_size(&self, _: &str) -> QueueResult<usize> {
        Ok(0)
    }

    async fn delayed_size(&self, _: &str) -> QueueResult<usize> {
        Ok(0)
    }

    async fn reserved_size(&self, _: &str) -> QueueResult<usize> {
        Ok(0)
    }

    async fn creation_time_of_oldest_pending_job(
        &self,
        _: &str,
    ) -> QueueResult<Option<chrono::DateTime<chrono::Utc>>> {
        Ok(None)
    }

    async fn clear(&self, _: &str) -> QueueResult<()> {
        Ok(())
    }
}
