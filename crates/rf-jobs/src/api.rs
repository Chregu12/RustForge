//! Synchronous public API for job dispatching
//!
//! This module provides a synchronous public API while using async operations internally.
//! This follows Laravel's pattern where job dispatch operations appear synchronous to the user.

use crate::error::QueueError;
use crate::job::Job;
use crate::queue::{queue_bridge, QueueManager, QueuePriority};
use std::time::Duration;
use uuid::Uuid;

fn dispatch_prepared<J: Job>(
    manager: &QueueManager,
    job: J,
    queue: Option<&str>,
    priority: Option<QueuePriority>,
    delay: Option<Duration>,
) -> Result<Uuid, QueueError> {
    let dispatch = manager.prepare_dispatch(job, queue, priority)?;
    queue_bridge().block_on(dispatch.enqueue(delay))
}

/// Dispatch a job using its class route and queue default (synchronous API).
pub fn dispatch<J: Job>(manager: &QueueManager, job: J) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, None, None, None)
}

/// Dispatch to an explicit queue on the selected or class-routed connection.
pub fn dispatch_to<J: Job>(
    manager: &QueueManager,
    job: J,
    queue: &str,
) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, Some(queue), None, None)
}

/// Dispatch a delayed job using its class route and queue default.
pub fn dispatch_later<J: Job>(
    manager: &QueueManager,
    job: J,
    delay: Duration,
) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, None, None, Some(delay))
}

/// Dispatch a delayed job to an explicit queue on the selected or class-routed connection.
pub fn dispatch_later_to<J: Job>(
    manager: &QueueManager,
    job: J,
    queue: &str,
    delay: Duration,
) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, Some(queue), None, Some(delay))
}

/// Dispatch with the priority suffix on the job's routed or default queue.
pub fn dispatch_with_priority<J: Job>(
    manager: &QueueManager,
    job: J,
    priority: QueuePriority,
) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, None, Some(priority), None)
}

/// Dispatch to an explicit queue with priority on the selected or class-routed connection.
pub fn dispatch_on<J: Job>(
    manager: &QueueManager,
    job: J,
    queue: &str,
    priority: QueuePriority,
) -> Result<Uuid, QueueError> {
    dispatch_prepared(manager, job, Some(queue), Some(priority), None)
}

/// Get queue size (synchronous API)
pub fn queue_size(queue_manager: &QueueManager, queue: &str) -> Result<u64, QueueError> {
    let manager = queue_manager.clone();
    let queue = queue.to_owned();
    queue_bridge().block_on(async move { manager.size(&queue).await })
}

/// Clear a queue (synchronous API)
pub fn clear_queue(queue_manager: &QueueManager, queue: &str) -> Result<(), QueueError> {
    let manager = queue_manager.clone();
    let queue = queue.to_owned();
    queue_bridge().block_on(async move { manager.clear(&queue).await })
}

/// Retry a failed job by ID (synchronous API)
pub fn retry_failed(queue_manager: &QueueManager, job_id: Uuid) -> Result<(), QueueError> {
    let manager = queue_manager.clone();
    queue_bridge().block_on(async move { manager.retry_failed(job_id).await })
}

/// Clear all failed jobs (synchronous API)
pub fn clear_failed_jobs(queue_manager: &QueueManager) -> Result<(), QueueError> {
    let manager = queue_manager.clone();
    queue_bridge().block_on(async move { manager.clear_failed().await })
}

/// Synchronous QueueManager wrapper
///
/// Provides a synchronous API for queue operations while maintaining
/// async operations internally.
pub struct SyncQueueManager {
    inner: QueueManager,
}

impl SyncQueueManager {
    /// Create new synchronous queue manager
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_jobs::SyncQueueManager;
    ///
    /// let manager = SyncQueueManager::new("redis://localhost:6379")
    ///     .expect("Failed to create queue manager");
    /// ```
    pub fn new(redis_url: &str) -> Result<Self, QueueError> {
        let redis_url = redis_url.to_owned();
        let inner = queue_bridge().block_on(async move { QueueManager::new(&redis_url).await })?;
        Ok(Self { inner })
    }

    /// Get reference to inner async queue manager
    pub fn inner(&self) -> &QueueManager {
        &self.inner
    }

    /// Register a named Redis connection shared with the underlying manager.
    pub fn register_connection(&self, name: &str, redis_url: &str) -> Result<(), QueueError> {
        self.inner.register_connection(name, redis_url)
    }

    /// Select a connection for all dispatch and direct operations on the returned wrapper.
    pub fn for_connection(&self, name: &str) -> Result<Self, QueueError> {
        Ok(Self::from(self.inner.for_connection(name)?))
    }

    /// Dispatch a job (synchronous API)
    pub fn dispatch<J: Job>(&self, job: J) -> Result<Uuid, QueueError> {
        dispatch(&self.inner, job)
    }

    /// Dispatch a job to a specific queue (synchronous API)
    pub fn dispatch_to<J: Job>(&self, job: J, queue: &str) -> Result<Uuid, QueueError> {
        dispatch_to(&self.inner, job, queue)
    }

    /// Dispatch a job with delay (synchronous API)
    pub fn dispatch_later<J: Job>(&self, job: J, delay: Duration) -> Result<Uuid, QueueError> {
        dispatch_later(&self.inner, job, delay)
    }

    /// Dispatch a delayed job to an explicit queue (synchronous API).
    pub fn dispatch_later_to<J: Job>(
        &self,
        job: J,
        queue: &str,
        delay: Duration,
    ) -> Result<Uuid, QueueError> {
        dispatch_later_to(&self.inner, job, queue, delay)
    }

    /// Dispatch to an explicit queue with priority (synchronous API).
    pub fn dispatch_on<J: Job>(
        &self,
        job: J,
        queue: &str,
        priority: QueuePriority,
    ) -> Result<Uuid, QueueError> {
        dispatch_on(&self.inner, job, queue, priority)
    }

    /// Dispatch a job with priority (synchronous API)
    pub fn dispatch_with_priority<J: Job>(
        &self,
        job: J,
        priority: QueuePriority,
    ) -> Result<Uuid, QueueError> {
        dispatch_with_priority(&self.inner, job, priority)
    }

    /// Get queue size (synchronous API)
    pub fn size(&self, queue: &str) -> Result<u64, QueueError> {
        queue_size(&self.inner, queue)
    }

    /// Clear a queue (synchronous API)
    pub fn clear(&self, queue: &str) -> Result<(), QueueError> {
        clear_queue(&self.inner, queue)
    }
}

impl From<QueueManager> for SyncQueueManager {
    fn from(inner: QueueManager) -> Self {
        Self { inner }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Job, JobContext, JobResult};
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestJob {
        value: i32,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self, _ctx: JobContext) -> JobResult {
            Ok(())
        }
    }

    #[test]
    fn test_sync_queue_manager_new() {
        // This will fail if Redis is not available, but demonstrates the sync API
        let result = SyncQueueManager::new("redis://localhost:6379");

        // We expect this to either succeed or fail with a connection error
        // The important part is that the API is synchronous
        match result {
            Ok(_manager) => {
                // Success - Redis was available
            }
            Err(QueueError::ConnectionError(_)) => {
                // Expected if Redis is not running
            }
            Err(e) => {
                panic!("Unexpected error: {:?}", e);
            }
        }
    }

    #[tokio::test]
    async fn test_sync_dispatch() {
        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = SyncQueueManager::new(&url).unwrap();
        let queue = format!("test-sync-{}", Uuid::new_v4());

        // Warm the pool from this current-thread runtime before the sync dispatch.
        assert_eq!(manager.inner().size(&queue).await.unwrap(), 0);
        let id = manager.dispatch_to(TestJob { value: 42 }, &queue).unwrap();
        let payload = manager.inner().pop_nowait(&queue).await.unwrap().unwrap();
        assert_eq!(payload.id, id);
        assert_eq!(payload.queue, queue);
    }
}
