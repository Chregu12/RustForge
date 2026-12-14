//! Redis queue backend for production
//!
//! Provides a production-ready queue implementation using Redis as the backend.
//! Jobs are stored persistently and survive application restarts.
//!
//! ## Features
//!
//! - **Persistent**: Jobs stored in Redis survive restarts
//! - **Distributed**: Multiple workers can process from same queue
//! - **Delayed Jobs**: Jobs scheduled for future execution
//! - **Failed Jobs**: Failed jobs tracked separately
//! - **Connection Pooling**: Efficient connection management
//!
//! Redis must allow `EVAL` for atomic promotion of due jobs. Retry backoff
//! starts at one minute and doubles up to 12 hours.
//!
//! ## Example
//!
//! ```no_run
//! use rf_queue::{RedisQueue, Queue, Job, JobMetadata};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let queue = RedisQueue::new("redis://localhost:6379", "default").await?;
//!
//! // Push job to queue
//! # use serde::{Serialize, Deserialize};
//! # use async_trait::async_trait;
//! # #[derive(Serialize, Deserialize)]
//! # struct SendEmailJob { to: String }
//! # #[async_trait]
//! # impl Job for SendEmailJob {
//! #     async fn handle(&self) -> Result<(), rf_queue::QueueError> { Ok(()) }
//! #     fn job_type(&self) -> &'static str { "send_email" }
//! # }
//! let job = SendEmailJob { to: "user@example.com".to_string() };
//! let metadata = JobMetadata::new(&job)?;
//! queue.push(metadata).await?;
//! # Ok(())
//! # }
//! ```

#[cfg(feature = "redis-backend")]
use crate::error::{QueueError, QueueResult};
#[cfg(feature = "redis-backend")]
use crate::job::JobMetadata;
#[cfg(feature = "redis-backend")]
use crate::queue::Queue;
#[cfg(feature = "redis-backend")]
use async_trait::async_trait;
#[cfg(feature = "redis-backend")]
use deadpool_redis::{Config, Pool, Runtime};
#[cfg(feature = "redis-backend")]
use redis::AsyncCommands;

#[cfg(feature = "redis-backend")]
const JOB_METADATA_TTL_SECONDS: u64 = 24 * 60 * 60;
#[cfg(feature = "redis-backend")]
const MAX_RETRY_DELAY_SECONDS: u64 = JOB_METADATA_TTL_SECONDS / 2;

#[cfg(feature = "redis-backend")]
/// Redis queue backend
///
/// Provides a production-ready queue implementation using Redis.
/// Jobs are stored in Redis lists for reliability and distributed processing.
#[derive(Clone)]
pub struct RedisQueue {
    pool: Pool,
    prefix: String,
}

#[cfg(feature = "redis-backend")]
impl RedisQueue {
    /// Create new Redis queue
    ///
    /// # Arguments
    ///
    /// * `redis_url` - Redis connection URL (e.g., "redis://localhost:6379")
    /// * `prefix` - Queue prefix for namespacing
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rf_queue::RedisQueue;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let queue = RedisQueue::new("redis://localhost:6379", "myapp").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(redis_url: &str, prefix: &str) -> QueueResult<Self> {
        let cfg = Config::from_url(redis_url);
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        // Test connection
        let mut conn = pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        tracing::info!(prefix = %prefix, "Redis queue initialized");

        Ok(Self {
            pool,
            prefix: prefix.to_string(),
        })
    }

    /// Get queue key for a specific queue name
    fn queue_key(&self, queue: &str) -> String {
        format!("{}:queue:{}", self.prefix, queue)
    }

    /// Get delayed jobs key for a specific queue
    fn delayed_key(&self, queue: &str) -> String {
        format!("{}:delayed:{}", self.prefix, queue)
    }

    /// Get failed jobs key for a specific queue
    fn failed_key(&self, queue: &str) -> String {
        format!("{}:failed:{}", self.prefix, queue)
    }

    /// Get processing jobs key for a specific queue
    fn processing_key(&self, queue: &str) -> String {
        format!("{}:processing:{}", self.prefix, queue)
    }

    /// Get job data key
    fn job_key(&self, job_id: &str) -> String {
        format!("{}:job:{}", self.prefix, job_id)
    }

    /// Move delayed jobs that are ready to execute
    async fn move_delayed_jobs(&self, queue: &str) -> QueueResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let delayed_key = self.delayed_key(queue);
        let queue_key = self.queue_key(queue);

        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        const BATCH_SIZE: usize = 100;
        // Both keys are updated in one Redis operation. Write to the ready list
        // before removing from the delayed set, since a script error does not
        // roll back commands that already ran.
        const PROMOTE: &str = r#"
            local jobs = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
            if #jobs > 0 then
                redis.call('LPUSH', KEYS[2], unpack(jobs))
                redis.call('ZREM', KEYS[1], unpack(jobs))
            end
            return #jobs
        "#;

        loop {
            let promoted: usize = redis::cmd("EVAL")
                .arg(PROMOTE)
                .arg(2)
                .arg(&delayed_key)
                .arg(&queue_key)
                .arg(now)
                .arg(BATCH_SIZE)
                .query_async(&mut *conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;
            if promoted > 0 {
                tracing::debug!(%queue, promoted, "Moved delayed jobs to ready queue");
            }
            if promoted < BATCH_SIZE {
                break;
            }
        }

        Ok(())
    }
}

#[cfg(feature = "redis-backend")]
#[async_trait]
impl Queue for RedisQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        let job_id = metadata.id.clone();
        let queue_name = metadata.queue.clone();

        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let job_data = metadata.to_bytes()?;
        let job_data_str = String::from_utf8(job_data.clone())
            .map_err(|e| QueueError::SerializationError(e.to_string()))?;

        // Store job data
        let job_key = self.job_key(&job_id);
        conn.set_ex::<_, _, ()>(&job_key, job_data, JOB_METADATA_TTL_SECONDS)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        // If delayed, add to delayed sorted set
        if let Some(execute_at) = metadata.execute_at {
            let delayed_key = self.delayed_key(&queue_name);
            let score = execute_at.unix_timestamp() as f64;

            conn.zadd::<_, _, _, ()>(&delayed_key, &job_data_str, score)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            tracing::debug!(
                job_id = %job_id,
                queue = %queue_name,
                execute_at = %execute_at,
                "Job scheduled for delayed execution"
            );
        } else {
            // Add to ready queue
            let queue_key = self.queue_key(&queue_name);

            conn.lpush::<_, _, ()>(&queue_key, &job_data_str)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            tracing::debug!(
                job_id = %job_id,
                queue = %queue_name,
                "Job pushed to ready queue"
            );
        }

        Ok(job_id)
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        // First, move any delayed jobs that are ready
        self.move_delayed_jobs(queue).await?;

        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let queue_key = self.queue_key(queue);
        let processing_key = self.processing_key(queue);

        // Use BRPOPLPUSH for atomic move from queue to processing
        // Timeout of 1 second
        let result: Option<String> = conn
            .brpoplpush(&queue_key, &processing_key, 1.0)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        if let Some(job_data) = result {
            let metadata = JobMetadata::from_bytes(job_data.as_bytes())?;

            tracing::debug!(
                job_id = %metadata.id,
                queue = %queue,
                "Job reserved for processing"
            );

            Ok(Some(metadata))
        } else {
            Ok(None)
        }
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let job_key = self.job_key(job_id);

        // Read job data first so we can remove the entry from the processing list
        let job_data: Option<Vec<u8>> = conn
            .get(&job_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        if let Some(data) = job_data {
            let metadata = JobMetadata::from_bytes(&data)?;
            let processing_key = self.processing_key(&metadata.queue);

            // Remove job from the processing list (count=1 removes the first match)
            let _: i64 = redis::cmd("LREM")
                .arg(&processing_key)
                .arg(1i64)
                .arg(String::from_utf8_lossy(&data).as_ref())
                .query_async(&mut *conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;
        }

        // Delete job data
        conn.del::<_, ()>(&job_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        tracing::debug!(job_id = %job_id, "Job completed and removed from processing list");

        Ok(())
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let job_key = self.job_key(job_id);

        // Get job data
        let job_data: Option<Vec<u8>> = conn
            .get(&job_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        if let Some(data) = job_data {
            let mut metadata = JobMetadata::from_bytes(&data)?;
            let processing_key = self.processing_key(&metadata.queue);
            let failed_key = self.failed_key(&metadata.queue);

            metadata.mark_error(error.to_string());

            // Remove from processing list before moving to failed queue
            let _: i64 = redis::cmd("LREM")
                .arg(&processing_key)
                .arg(1i64)
                .arg(String::from_utf8_lossy(&data).as_ref())
                .query_async(&mut *conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            // Store in failed queue
            let failed_data = metadata.to_bytes()?;
            conn.lpush::<_, _, ()>(&failed_key, failed_data)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            // Delete original job data
            conn.del::<_, ()>(&self.job_key(job_id))
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            tracing::warn!(
                job_id = %job_id,
                error = %error,
                queue = %metadata.queue,
                "Job marked as failed and removed from processing list"
            );
        }

        Ok(())
    }

    async fn retry(&self, mut metadata: JobMetadata) -> QueueResult<()> {
        if !metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".to_string()));
        }

        // Remove from processing list before re-enqueuing to avoid duplicates
        {
            let mut conn = self
                .pool
                .get()
                .await
                .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

            let processing_key = self.processing_key(&metadata.queue);
            let current_data = metadata.to_bytes().and_then(|b| {
                String::from_utf8(b).map_err(|e| QueueError::SerializationError(e.to_string()))
            })?;

            let _: i64 = redis::cmd("LREM")
                .arg(&processing_key)
                .arg(1i64)
                .arg(&current_data)
                .query_async(&mut *conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;
        }

        metadata.mark_attempt();

        // Leave at least half the metadata lifetime for the retried job to be
        // reserved and acknowledged after it becomes due.
        let exp = metadata.attempts.saturating_sub(1);
        let delay_secs = 2_u64
            .saturating_pow(exp)
            .saturating_mul(60)
            .min(MAX_RETRY_DELAY_SECONDS);
        let execute_at =
            time::OffsetDateTime::now_utc() + time::Duration::seconds(delay_secs as i64);
        metadata.execute_at = Some(execute_at);

        tracing::info!(
            job_id = %metadata.id,
            attempt = %metadata.attempts,
            delay_secs = %delay_secs,
            "Retrying job with exponential backoff"
        );

        self.push(metadata).await?;
        Ok(())
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let queue_key = self.queue_key(queue);

        let size: usize = conn
            .llen(&queue_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        Ok(size)
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        let queue_key = self.queue_key(queue);
        let delayed_key = self.delayed_key(queue);
        let processing_key = self.processing_key(queue);
        let failed_key = self.failed_key(queue);

        // Delete all queue-related keys
        conn.del::<_, ()>(&[&queue_key, &delayed_key, &processing_key, &failed_key])
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        tracing::info!(queue = %queue, "Queue cleared");

        Ok(())
    }
}

#[cfg(all(test, feature = "redis-backend"))]
pub(crate) fn redis_test_settings() -> (String, String) {
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL")
        .expect("set RF_QUEUE_TEST_REDIS_URL to an isolated test Redis instance");
    let prefix = format!("rf-queue-test-{}", uuid::Uuid::new_v4());
    (url, prefix)
}

#[cfg(all(test, feature = "redis-backend"))]
mod tests {
    use super::*;
    use crate::job::Job;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use std::time::Duration;

    #[derive(Serialize, Deserialize)]
    struct TestJob {
        message: String,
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

    struct TestRedis {
        url: String,
        prefix: String,
    }

    impl TestRedis {
        fn from_env() -> Self {
            let (url, prefix) = redis_test_settings();
            Self { url, prefix }
        }

        async fn connect(&self) -> RedisQueue {
            RedisQueue::new(&self.url, &self.prefix)
                .await
                .expect("connect to the isolated test Redis instance")
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_push_and_reserve() {
        let queue = TestRedis::from_env().connect().await;
        let job = TestJob {
            message: "test".into(),
        };
        let job_id = queue.push(JobMetadata::new(&job).unwrap()).await.unwrap();

        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.id, job_id);
        assert_eq!(reserved.job_type, "test_job");
        assert_eq!(queue.size("default").await.unwrap(), 0);

        queue.complete(&job_id).await.unwrap();
        let mut connection = queue.pool.get().await.unwrap();
        let processing: usize = connection
            .llen(queue.processing_key("default"))
            .await
            .unwrap();
        assert_eq!(processing, 0);
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_queue_size() {
        let queue = TestRedis::from_env().connect().await;
        assert_eq!(queue.size("default").await.unwrap(), 0);

        let job = TestJob {
            message: "test".into(),
        };
        queue.push(JobMetadata::new(&job).unwrap()).await.unwrap();

        assert_eq!(queue.size("default").await.unwrap(), 1);
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_delayed_jobs() {
        let queue = TestRedis::from_env().connect().await;
        let job = TestJob {
            message: "delayed".into(),
        };
        let metadata = JobMetadata::new_delayed(&job, Duration::from_secs(3600)).unwrap();
        let job_id = queue.push(metadata).await.unwrap();

        queue.move_delayed_jobs("default").await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);

        // Make the queued job eligible without waiting for a wall-clock deadline.
        let mut connection = queue.pool.get().await.unwrap();
        let delayed_key = queue.delayed_key("default");
        let delayed: Vec<String> = connection.zrange(&delayed_key, 0, -1).await.unwrap();
        assert_eq!(delayed.len(), 1);
        let _: usize = connection
            .zadd(
                &delayed_key,
                &delayed[0],
                time::OffsetDateTime::now_utc().unix_timestamp() - 1,
            )
            .await
            .unwrap();
        drop(connection);

        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.id, job_id);
        assert_eq!(queue.size("default").await.unwrap(), 0);
        queue.complete(&job_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_delayed_promotion_keeps_the_job_if_ready_list_write_fails() {
        let queue = TestRedis::from_env().connect().await;
        let job = TestJob {
            message: "due".into(),
        };
        let mut metadata = JobMetadata::new(&job).unwrap();
        metadata.execute_at = Some(time::OffsetDateTime::now_utc() - time::Duration::seconds(1));
        let job_id = queue.push(metadata).await.unwrap();

        let ready_key = queue.queue_key("default");
        let delayed_key = queue.delayed_key("default");
        let mut connection = queue.pool.get().await.unwrap();
        let _: () = connection.set(&ready_key, "not a list").await.unwrap();
        assert!(matches!(
            queue.move_delayed_jobs("default").await,
            Err(QueueError::Backend(_))
        ));
        let delayed: usize = connection.zcard(&delayed_key).await.unwrap();
        assert_eq!(delayed, 1);

        let _: usize = connection.del(&ready_key).await.unwrap();
        let (first, second) = tokio::join!(
            queue.move_delayed_jobs("default"),
            queue.move_delayed_jobs("default")
        );
        first.unwrap();
        second.unwrap();
        let delayed: usize = connection.zcard(&delayed_key).await.unwrap();
        assert_eq!(delayed, 0);
        assert_eq!(queue.size("default").await.unwrap(), 1);
        assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, job_id);
        queue.complete(&job_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_job_survives_queue_reconnect() {
        let redis = TestRedis::from_env();
        let queue = redis.connect().await;
        let job = TestJob {
            message: "persistent".into(),
        };
        let job_id = queue.push(JobMetadata::new(&job).unwrap()).await.unwrap();

        // Keep the namespace when creating a new queue client and pool.
        drop(queue);
        let queue = redis.connect().await;
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.id, job_id);
        queue.complete(&job_id).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_retry_with_backoff() {
        let queue = TestRedis::from_env().connect().await;
        let job = TestJob {
            message: "retry".into(),
        };
        let job_id = queue.push(JobMetadata::new(&job).unwrap()).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        let before_retry = time::OffsetDateTime::now_utc().unix_timestamp();
        queue.retry(reserved).await.unwrap();
        let after_retry = time::OffsetDateTime::now_utc().unix_timestamp();

        let mut connection = queue.pool.get().await.unwrap();
        let processing: usize = connection
            .llen(queue.processing_key("default"))
            .await
            .unwrap();
        assert_eq!(processing, 0);
        let delayed: Vec<(String, i64)> = connection
            .zrange_withscores(queue.delayed_key("default"), 0, -1)
            .await
            .unwrap();
        let [(data, scheduled_at)] = delayed.as_slice() else {
            panic!("expected exactly one delayed retry");
        };
        let retry = JobMetadata::from_bytes(data.as_bytes()).unwrap();
        assert_eq!(retry.id, job_id);
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.execute_at.unwrap().unix_timestamp(), *scheduled_at);
        assert!((before_retry + 60..=after_retry + 60).contains(scheduled_at));
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn test_redis_high_attempt_count_has_a_bounded_backoff() {
        let queue = TestRedis::from_env().connect().await;
        let job = TestJob {
            message: "retry".into(),
        };
        let mut metadata = JobMetadata::new(&job).unwrap();
        metadata.max_retries = u32::MAX;
        metadata.attempts = u32::MAX - 1;
        let job_id = queue.push(metadata).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        let before_retry = time::OffsetDateTime::now_utc().unix_timestamp();
        queue.retry(reserved).await.unwrap();
        let after_retry = time::OffsetDateTime::now_utc().unix_timestamp();

        let mut connection = queue.pool.get().await.unwrap();
        let delayed: Vec<(String, i64)> = connection
            .zrange_withscores(queue.delayed_key("default"), 0, -1)
            .await
            .unwrap();
        let [(data, scheduled_at)] = delayed.as_slice() else {
            panic!("expected exactly one delayed retry");
        };
        let retry = JobMetadata::from_bytes(data.as_bytes()).unwrap();
        assert_eq!(retry.id, job_id);
        assert_eq!(retry.attempts, u32::MAX);
        let max_backoff = MAX_RETRY_DELAY_SECONDS as i64;
        assert!((before_retry + max_backoff..=after_retry + max_backoff).contains(scheduled_at));
    }
}
