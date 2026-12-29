//! Redis queue backend for production
//!
//! Redis stores queued jobs independently of the application process.
//! Configure Redis durability for server restarts and lease recovery for worker exits.
//!
//! ## Features
//!
//! - **Leases**: Optional reservation recovery after a worker stops
//! - **Distributed**: Multiple workers can process from same queue
//! - **Delayed Jobs**: Jobs scheduled for future execution
//! - **Failed Jobs**: Failed jobs tracked separately
//! - **Connection Pooling**: Efficient connection management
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
use crate::facade::shared_bridge;
#[cfg(feature = "redis-backend")]
use crate::job::JobMetadata;
#[cfg(feature = "redis-backend")]
use crate::queue::{JobOutcome, JobReservation, Queue};
use crate::EnqueuePolicy;
#[cfg(feature = "redis-backend")]
use async_trait::async_trait;
#[cfg(feature = "redis-backend")]
use deadpool_redis::{Config, Pool, Runtime};
#[cfg(feature = "redis-backend")]
use redis::AsyncCommands;
#[cfg(feature = "redis-backend")]
use std::time::Duration;

#[cfg(feature = "redis-backend")]
const JOB_INDEX_TTL_SECS: u64 = 86_400;
#[cfg(feature = "redis-backend")]
const LEASE_RECEIPT_BYTES: usize = 32;

#[cfg(feature = "redis-backend")]
/// Redis queue backend
///
/// Jobs are stored in Redis lists. Configure server persistence and enable
/// reservation recovery when running distributed workers.
#[derive(Clone)]
pub struct RedisQueue {
    pool: Pool,
    prefix: String,
    reservation_timeout: Option<Duration>,
}

#[cfg(feature = "redis-backend")]
impl RedisQueue {
    const IO_TIMEOUT: Duration = Duration::from_secs(5);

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
        let queue = Self::connect_lazy(redis_url, prefix)?;
        let mut conn = queue.connection().await?;

        redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        tracing::info!(prefix = %prefix, "Redis queue initialized");

        Ok(queue)
    }

    /// Prepare a connection pool without requiring a running Redis primary.
    /// Use this constructor with a failover queue that must start during an outage.
    pub fn connect_lazy(redis_url: &str, prefix: &str) -> QueueResult<Self> {
        let info = rf_tls::redis::connection_info(redis_url).map_err(|_| {
            QueueError::ConfigError("Invalid Redis URL or pure ML-KEM TLS policy".into())
        })?;
        let cfg = Config::from_connection_info(info);
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(|e| QueueError::ConnectionError(e.to_string()))?;

        Ok(Self {
            pool,
            prefix: prefix.to_owned(),
            reservation_timeout: None,
        })
    }

    /// Enable recovery of jobs left in flight by stopped workers.
    ///
    /// The timeout is the minimum reservation duration. Each lease also covers
    /// the job's handler timeout plus one second for acknowledging the outcome.
    /// The next worker to poll the queue can reclaim an expired lease.
    ///
    /// Workers use receipts automatically. Manual consumers must use
    /// [`Queue::reserve_job`] and [`Queue::finish_job`] with this option enabled.
    pub fn with_reservation_timeout(mut self, timeout: Duration) -> QueueResult<Self> {
        if timeout.is_zero() {
            return Err(QueueError::ConfigError(
                "Redis reservation timeout must be positive".into(),
            ));
        }
        self.reservation_timeout = Some(timeout);
        Ok(self)
    }

    pub(crate) async fn connection(&self) -> QueueResult<deadpool_redis::Connection> {
        // A multiplexed Redis connection keeps an I/O task on the executor
        // where it was opened. Use the same executor for every checkout so
        // synchronous facade dispatch can reuse connections opened by a worker.
        let pool = self.pool.clone();
        shared_bridge()
            .run(async move {
                let mut connection = tokio::time::timeout(Self::IO_TIMEOUT, pool.get())
                    .await
                    .map_err(|_| {
                        QueueError::ConnectionError("Redis pool checkout timed out".into())
                    })?
                    .map_err(|error| QueueError::ConnectionError(error.to_string()))?;
                connection.set_response_timeout(Self::IO_TIMEOUT);
                Ok(connection)
            })
            .await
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

    fn lease_key(&self, queue: &str) -> String {
        format!("{}:leases:{}", self.prefix, queue)
    }

    fn recovered_attempts_key(&self, queue: &str) -> String {
        format!("{}:recovered-attempts:{}", self.prefix, queue)
    }

    fn enqueue_owners_key(&self, queue: &str) -> String {
        format!("{}:enqueue-owners:{}", self.prefix, queue)
    }

    fn enqueue_timers_key(&self, queue: &str) -> String {
        format!("{}:enqueue-timers:{}", self.prefix, queue)
    }

    fn require_legacy_reservations(&self) -> QueueResult<()> {
        if self.reservation_timeout.is_some() {
            return Err(QueueError::ConfigError(
                "Redis reservation recovery requires reserve_job and finish_job".into(),
            ));
        }
        Ok(())
    }

    async fn reserve_leased(
        &self,
        queue: &str,
        timeout: Duration,
    ) -> QueueResult<Option<JobReservation>> {
        let mut conn = self.connection().await?;
        self.move_delayed_jobs(&mut conn, queue).await?;

        // An expired lease is its own processing entry. Move it back to the
        // ready list before removing the entry so a write failure leaves it recoverable.
        let reserve = redis::Script::new(
            "
            local time = redis.call('TIME')
            local now = tonumber(time[1]) * 1000 + tonumber(time[2]) / 1000
            local expired = redis.call('ZRANGEBYSCORE', KEYS[2], '-inf', now, 'LIMIT', 0, 128)
            local recovered_type = redis.call('TYPE', KEYS[3]).ok
            if recovered_type ~= 'none' and recovered_type ~= 'hash' then
                return redis.error_reply('Invalid queue recovery state')
            end
            for _, entry in ipairs(expired) do
                local data = string.sub(entry, tonumber(ARGV[3]) + 1)
                local decoded, metadata = pcall(cjson.decode, data)
                local counts_attempts = decoded and type(metadata) == 'table'
                    and (metadata.max_attempts or metadata.max_exceptions
                        or metadata.retry_until or metadata.max_retries == 4294967295)
                    and type(metadata.id) == 'string'
                redis.call('LPUSH', KEYS[1], data)
                if counts_attempts then
                    redis.call('HINCRBY', KEYS[3], metadata.id, 1)
                end
                redis.call('ZREM', KEYS[2], entry)
            end

            local data = redis.call('LINDEX', KEYS[1], -1)
            if not data then
                return
            end

            local decoded, metadata = pcall(cjson.decode, data)
            local handler_ms = 0
            local recovered = 0
            if decoded and type(metadata) == 'table' then
                if type(metadata.timeout_secs) == 'number' then
                    handler_ms = math.max(metadata.timeout_secs, 1) * 1000
                end
                if type(metadata.id) == 'string' then
                    recovered = tonumber(redis.call('HGET', KEYS[3], metadata.id)) or 0
                end
            end
            local lease_ms = math.max(tonumber(ARGV[1]), handler_ms + 1000)
            local entry = ARGV[2] .. data

            redis.call('ZADD', KEYS[2], now + lease_ms, entry)
            redis.call('RPOP', KEYS[1])
            return {entry, recovered}
            ",
        );
        let ready = self.queue_key(queue);
        let leases = self.lease_key(queue);
        let receipt = uuid::Uuid::new_v4().simple().to_string();
        let wait_until = tokio::time::Instant::now() + Duration::from_secs(1);

        // A Redis script cannot block, so poll only when lease recovery is enabled.
        loop {
            let entry: Option<(Vec<u8>, u64)> = reserve
                .key(&ready)
                .key(&leases)
                .key(self.recovered_attempts_key(queue))
                .arg(timeout.as_secs_f64() * 1000.0)
                .arg(&receipt)
                .arg(LEASE_RECEIPT_BYTES)
                .invoke_async(&mut *conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            if let Some((entry, recovered)) = entry {
                let data = &entry[LEASE_RECEIPT_BYTES..];
                let mut metadata = JobMetadata::from_bytes(data)?;
                metadata.attempts = metadata
                    .attempts
                    .saturating_add(u32::try_from(recovered).unwrap_or(u32::MAX));
                if self
                    .begin_leased_policy(&mut conn, &metadata, &entry)
                    .await?
                {
                    return Ok(Some(JobReservation {
                        receipt: Some(entry),
                        ..metadata.into()
                    }));
                }
                drop(conn);
                self.finish_leased(metadata, entry, JobOutcome::Completed)
                    .await?;
                if tokio::time::Instant::now() >= wait_until {
                    return Ok(None);
                }
                conn = self.connection().await?;
                continue;
            }

            let now = tokio::time::Instant::now();
            if now >= wait_until {
                return Ok(None);
            }
            tokio::time::sleep_until((now + Duration::from_millis(100)).min(wait_until)).await;
        }
    }

    async fn begin_leased_policy(
        &self,
        connection: &mut deadpool_redis::Connection,
        job: &JobMetadata,
        receipt: &[u8],
    ) -> QueueResult<bool> {
        let Some(policy) = &job.enqueue_policy else {
            return Ok(true);
        };
        let mode = match policy {
            EnqueuePolicy::Debounce { .. } => "debounce",
            EnqueuePolicy::Unique {
                until_processing: true,
                ..
            } => "unlock",
            _ => return Ok(true),
        };
        redis::Script::new(
            "
            local owner = redis.call('HGET', KEYS[2], ARGV[2])
            if ARGV[1] == 'debounce' then
                return owner == ARGV[3]
            end
            if owner == ARGV[3] and redis.call('ZSCORE', KEYS[1], ARGV[4]) then
                redis.call('ZREM', KEYS[3], ARGV[2])
                redis.call('HDEL', KEYS[2], ARGV[2])
            end
            return 1
            ",
        )
        .key(self.lease_key(&job.queue))
        .key(self.enqueue_owners_key(&job.queue))
        .key(self.enqueue_timers_key(&job.queue))
        .arg(mode)
        .arg(policy.field(job))
        .arg(&job.id)
        .arg(receipt)
        .invoke_async(&mut **connection)
        .await
        .map_err(|error| QueueError::Backend(error.to_string()))
    }

    async fn finish_leased(
        &self,
        mut metadata: JobMetadata,
        receipt: Vec<u8>,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        let (action, data, score) = match outcome {
            JobOutcome::Completed => ("complete", Vec::new(), 0.0),
            JobOutcome::Failed(error) => {
                metadata.mark_error(error);
                ("fail", metadata.to_bytes()?, 0.0)
            }
            JobOutcome::Retry(error) => {
                if !metadata.can_retry() {
                    return Err(QueueError::JobFailed("Max retries exceeded".into()));
                }
                if metadata.release_after.is_none() {
                    metadata.mark_error(error);
                }
                metadata.mark_attempt();
                let score = Self::schedule_retry(&mut metadata)?;
                ("retry", metadata.to_bytes()?, score)
            }
        };
        let mut conn = self.connection().await?;
        let finished: bool = redis::Script::new(
            "
            if not redis.call('ZSCORE', KEYS[1], ARGV[1]) then
                return 0
            end
            local recovered_type = redis.call('TYPE', KEYS[5]).ok
            if recovered_type ~= 'none' and recovered_type ~= 'hash' then
                return redis.error_reply('Invalid queue recovery state')
            end
            local original = string.sub(ARGV[1], tonumber(ARGV[5]) + 1)
            local has_index = redis.call('GET', KEYS[4]) == original
            local field = ARGV[8]
            local owner = field ~= '' and redis.call('HGET', KEYS[6], field)
            local action = ARGV[2]
            if action == 'retry' and ARGV[9] == '1' and owner ~= ARGV[7] then
                action = 'complete'
            end

            if action == 'retry' then
                redis.call('ZADD', KEYS[3], ARGV[4], ARGV[3])
                redis.call('SET', KEYS[4], ARGV[3], 'EX', ARGV[6])
            elseif action == 'fail' then
                redis.call('LPUSH', KEYS[2], ARGV[3])
            end

            if action ~= 'retry' then
                if has_index then
                    redis.call('DEL', KEYS[4])
                end
                if owner == ARGV[7] then
                    redis.call('ZREM', KEYS[7], field)
                    redis.call('HDEL', KEYS[6], field)
                end
            end
            redis.call('HDEL', KEYS[5], ARGV[7])
            redis.call('ZREM', KEYS[1], ARGV[1])
            return 1
            ",
        )
        .key(self.lease_key(&metadata.queue))
        .key(self.failed_key(&metadata.queue))
        .key(self.delayed_key(&metadata.queue))
        .key(self.job_key(&metadata.id))
        .key(self.recovered_attempts_key(&metadata.queue))
        .key(self.enqueue_owners_key(&metadata.queue))
        .key(self.enqueue_timers_key(&metadata.queue))
        .arg(receipt)
        .arg(action)
        .arg(data)
        .arg(score)
        .arg(LEASE_RECEIPT_BYTES)
        .arg(JOB_INDEX_TTL_SECS)
        .arg(&metadata.id)
        .arg(
            metadata
                .enqueue_policy
                .as_ref()
                .map(|policy| policy.field(&metadata))
                .unwrap_or_default(),
        )
        .arg(matches!(
            &metadata.enqueue_policy,
            Some(EnqueuePolicy::Debounce { .. })
        ))
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| QueueError::Backend(e.to_string()))?;

        if !finished {
            return Err(QueueError::JobNotFound(metadata.id));
        }
        tracing::debug!(job_id = %metadata.id, queue = %metadata.queue, action, "Reservation finished");
        Ok(())
    }

    fn schedule_retry(metadata: &mut JobMetadata) -> QueueResult<f64> {
        metadata.validate_backoff()?;
        let configured = metadata.configured_retry_at(metadata.attempts)?;
        let at = configured.unwrap_or_else(|| Self::retry_at(metadata.attempts));
        metadata.execute_at = Some(at);
        let score = Self::delayed_score(at);
        // Redis stores seconds as a double. A poll strictly before the
        // deadline can round to the same score, so advance explicit scores.
        Ok(if configured.is_some() {
            score.next_up()
        } else {
            score
        })
    }

    fn retry_at(attempts: u32) -> time::OffsetDateTime {
        let exponent = attempts.saturating_sub(1).min(62);
        let now = time::OffsetDateTime::now_utc();
        60_i64
            .checked_mul(1_i64 << exponent)
            .map(time::Duration::seconds)
            .and_then(|delay| now.checked_add(delay))
            .unwrap_or(time::PrimitiveDateTime::MAX.assume_utc())
    }

    fn delayed_score(at: time::OffsetDateTime) -> f64 {
        // Keep scores in seconds for compatibility with existing delayed jobs.
        at.unix_timestamp() as f64 + f64::from(at.nanosecond()) / 1_000_000_000.0
    }

    /// Move delayed jobs that are ready to execute.
    async fn move_delayed_jobs(
        &self,
        conn: &mut deadpool_redis::Connection,
        queue: &str,
    ) -> QueueResult<()> {
        const BATCH_SIZE: usize = 128;
        // Redis scripts do not roll back on command errors. Write the destination
        // before removing each source, within one serialized script invocation.
        let promote = redis::Script::new(
            "
            local jobs = redis.call('ZRANGEBYSCORE', KEYS[1], '-inf', ARGV[1], 'LIMIT', 0, ARGV[2])
            for _, job in ipairs(jobs) do
                redis.call('LPUSH', KEYS[2], job)
                redis.call('ZREM', KEYS[1], job)
            end
            return #jobs
            ",
        );
        let delayed_key = self.delayed_key(queue);
        let queue_key = self.queue_key(queue);
        let now = Self::delayed_score(time::OffsetDateTime::now_utc());

        loop {
            let moved: usize = promote
                .key(&delayed_key)
                .key(&queue_key)
                .arg(now)
                .arg(BATCH_SIZE)
                .invoke_async(&mut **conn)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;
            if moved < BATCH_SIZE {
                return Ok(());
            }
        }
    }

    async fn finish(&self, job_id: &str, error: Option<&str>) -> QueueResult<()> {
        let mut conn = self.connection().await?;
        let job_key = self.job_key(job_id);
        let Some(data): Option<Vec<u8>> = conn
            .get(&job_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?
        else {
            return Ok(());
        };

        let mut metadata = JobMetadata::from_bytes(&data)?;
        let failed_data = if let Some(error) = error {
            metadata.mark_error(error.into());
            metadata.to_bytes()?
        } else {
            Vec::new()
        };

        // Compare the same bytes that were read from the index, including jobs
        // serialized by older versions, and ensure that they are still reserved.
        let finished: bool = redis::Script::new(
            "
            if redis.call('GET', KEYS[1]) ~= ARGV[1] or not redis.call('LPOS', KEYS[2], ARGV[1]) then
                return 0
            end
            local field = ARGV[3]
            local owner = field ~= '' and redis.call('HGET', KEYS[4], field)
            if ARGV[2] ~= '' then
                redis.call('LPUSH', KEYS[3], ARGV[2])
            end
            redis.call('LREM', KEYS[2], 1, ARGV[1])
            redis.call('DEL', KEYS[1])
            if owner == ARGV[4] then
                redis.call('ZREM', KEYS[5], field)
                redis.call('HDEL', KEYS[4], field)
            end
            return 1
            ",
        )
        .key(&job_key)
        .key(self.processing_key(&metadata.queue))
        .key(self.failed_key(&metadata.queue))
        .key(self.enqueue_owners_key(&metadata.queue))
        .key(self.enqueue_timers_key(&metadata.queue))
        .arg(&data)
        .arg(&failed_data)
        .arg(metadata.enqueue_policy.as_ref().map(|policy| policy.field(&metadata)).unwrap_or_default())
        .arg(job_id)
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| QueueError::Backend(e.to_string()))?;

        if finished {
            if error.is_some() {
                tracing::warn!(job_id, queue = %metadata.queue, "Job marked as failed");
            } else {
                tracing::debug!(job_id, queue = %metadata.queue, "Job completed");
            }
        }
        Ok(())
    }
}

#[cfg(feature = "redis-backend")]
#[async_trait]
impl Queue for RedisQueue {
    async fn push(&self, mut metadata: JobMetadata) -> QueueResult<String> {
        metadata.validate_backoff()?;
        metadata.prepare_enqueue_policy()?;
        let mut conn = self.connection().await?;
        let data = metadata.to_bytes()?;
        let (destination, score) = match metadata.execute_at {
            Some(at) => (
                self.delayed_key(&metadata.queue),
                Self::delayed_score(at).to_string(),
            ),
            None => (self.queue_key(&metadata.queue), String::new()),
        };

        if let Some(policy) = &metadata.enqueue_policy {
            static ENQUEUE: std::sync::LazyLock<redis::Script> = std::sync::LazyLock::new(|| {
                redis::Script::new(include_str!("redis_enqueue_policy.lua"))
            });
            let (mode, duration) = match policy {
                EnqueuePolicy::Unique { seconds, .. } => ("unique", *seconds),
                EnqueuePolicy::Debounce { .. } => ("debounce", 0),
            };
            return ENQUEUE
                .key(destination)
                .key(self.job_key(&metadata.id))
                .key(self.enqueue_owners_key(&metadata.queue))
                .key(self.enqueue_timers_key(&metadata.queue))
                .key(self.delayed_key(&metadata.queue))
                .arg(&data)
                .arg(score)
                .arg(JOB_INDEX_TTL_SECS)
                .arg(mode)
                .arg(policy.field(&metadata))
                .arg(&metadata.id)
                .arg(duration)
                .arg(self.job_key(""))
                .invoke_async(&mut *conn)
                .await
                .map_err(|error| QueueError::Backend(error.to_string()));
        }

        redis::Script::new(
            "
            if ARGV[2] == '' then
                redis.call('LPUSH', KEYS[1], ARGV[1])
            else
                redis.call('ZADD', KEYS[1], ARGV[2], ARGV[1])
            end
            redis.call('SET', KEYS[2], ARGV[1], 'EX', ARGV[3])
            ",
        )
        .key(destination)
        .key(self.job_key(&metadata.id))
        .arg(&data)
        .arg(score)
        .arg(JOB_INDEX_TTL_SECS)
        .invoke_async::<()>(&mut *conn)
        .await
        .map_err(|e| QueueError::Backend(e.to_string()))?;

        tracing::debug!(job_id = %metadata.id, queue = %metadata.queue, "Job enqueued");
        Ok(metadata.id)
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        self.require_legacy_reservations()?;
        let mut conn = self.connection().await?;
        self.move_delayed_jobs(&mut conn, queue).await?;

        let processing_key = self.processing_key(queue);

        for _ in 0..128 {
            // Atomically move a ready job to the processing list, waiting up to one second.
            let result: Option<Vec<u8>> = conn
                .brpoplpush(self.queue_key(queue), &processing_key, 1.0)
                .await
                .map_err(|e| QueueError::Backend(e.to_string()))?;

            let Some(data) = result else {
                return Ok(None);
            };
            let metadata = JobMetadata::from_bytes(&data)?;

            // A queued job may have outlived its index entry. Rebuild it from the
            // original bytes so completion and failure can still find the reservation.
            let (mode, field) = match &metadata.enqueue_policy {
                Some(policy @ EnqueuePolicy::Debounce { .. }) => {
                    ("debounce", policy.field(&metadata))
                }
                Some(
                    policy @ EnqueuePolicy::Unique {
                        until_processing: true,
                        ..
                    },
                ) => ("unlock", policy.field(&metadata)),
                _ => ("", String::new()),
            };
            let indexed: u8 = redis::Script::new(
                "
            if not redis.call('LPOS', KEYS[1], ARGV[1]) then
                return 0
            end
            if ARGV[3] ~= '' then
                local owner = redis.call('HGET', KEYS[3], ARGV[4])
                if ARGV[3] == 'debounce' and owner ~= ARGV[5] then
                    if redis.call('GET', KEYS[2]) == ARGV[1] then
                        redis.call('DEL', KEYS[2])
                    end
                    redis.call('LREM', KEYS[1], 1, ARGV[1])
                    return 2
                elseif ARGV[3] == 'unlock' and owner == ARGV[5] then
                    redis.call('ZREM', KEYS[4], ARGV[4])
                    redis.call('HDEL', KEYS[3], ARGV[4])
                end
            end
            redis.call('SET', KEYS[2], ARGV[1], 'EX', ARGV[2])
            return 1
            ",
            )
            .key(&processing_key)
            .key(self.job_key(&metadata.id))
            .key(self.enqueue_owners_key(queue))
            .key(self.enqueue_timers_key(queue))
            .arg(&data)
            .arg(JOB_INDEX_TTL_SECS)
            .arg(mode)
            .arg(field)
            .arg(&metadata.id)
            .invoke_async(&mut *conn)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

            if indexed == 2 {
                continue;
            }
            if indexed == 0 {
                return Ok(None);
            }
            tracing::debug!(job_id = %metadata.id, queue = %queue, "Job reserved for processing");
            return Ok(Some(metadata));
        }
        Ok(None)
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        if let Some(timeout) = self.reservation_timeout {
            self.reserve_leased(queue, timeout).await
        } else {
            self.reserve(queue)
                .await
                .map(|job| job.map(JobReservation::from))
        }
    }

    async fn finish_job(
        &self,
        reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        match reservation.receipt {
            Some(receipt) => {
                self.finish_leased(reservation.metadata, receipt, outcome)
                    .await
            }
            None => outcome.apply(self, reservation.metadata).await,
        }
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        self.require_legacy_reservations()?;
        self.finish(job_id, None).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        self.require_legacy_reservations()?;
        self.finish(job_id, Some(error)).await
    }

    async fn retry(&self, mut metadata: JobMetadata) -> QueueResult<()> {
        self.require_legacy_reservations()?;
        if !metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".to_string()));
        }

        let mut conn = self.connection().await?;
        let job_key = self.job_key(&metadata.id);
        let original: Option<Vec<u8>> = conn
            .get(&job_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;
        if let Some(data) = &original {
            let stored = JobMetadata::from_bytes(data)?;
            if stored.attempts != metadata.attempts || stored.queue != metadata.queue {
                return Ok(());
            }
        }

        metadata.mark_attempt();
        let score = Self::schedule_retry(&mut metadata)?;
        let data = metadata.to_bytes()?;

        // An empty original keeps the existing ability to retry fresh metadata.
        // For a reservation the index and processing entry must both still match.
        let moved: bool = redis::Script::new(
            "
            local current = redis.call('GET', KEYS[1])
            if ARGV[1] == '' then
                if current then
                    return 0
                end
            elseif current ~= ARGV[1] or not redis.call('LPOS', KEYS[2], ARGV[1]) then
                return 0
            end

            if ARGV[5] ~= '' and redis.call('HGET', KEYS[4], ARGV[5]) ~= ARGV[6] then
                if current then
                    redis.call('LREM', KEYS[2], 1, ARGV[1])
                    redis.call('DEL', KEYS[1])
                end
                return 0
            end
            redis.call('ZADD', KEYS[3], ARGV[3], ARGV[2])
            redis.call('SET', KEYS[1], ARGV[2], 'EX', ARGV[4])
            if current then
                redis.call('LREM', KEYS[2], 1, ARGV[1])
            end
            return 1
            ",
        )
        .key(&job_key)
        .key(self.processing_key(&metadata.queue))
        .key(self.delayed_key(&metadata.queue))
        .key(self.enqueue_owners_key(&metadata.queue))
        .arg(original.as_deref().unwrap_or_default())
        .arg(&data)
        .arg(score)
        .arg(JOB_INDEX_TTL_SECS)
        .arg(match &metadata.enqueue_policy {
            Some(policy @ EnqueuePolicy::Debounce { .. }) => policy.field(&metadata),
            _ => String::new(),
        })
        .arg(&metadata.id)
        .invoke_async(&mut *conn)
        .await
        .map_err(|e| QueueError::Backend(e.to_string()))?;

        if moved {
            tracing::info!(
                job_id = %metadata.id,
                attempt = %metadata.attempts,
                execute_at = ?metadata.execute_at,
                "Job scheduled for retry"
            );
        }
        Ok(())
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let mut conn = self.connection().await?;

        let queue_key = self.queue_key(queue);

        let size: usize = conn
            .llen(&queue_key)
            .await
            .map_err(|e| QueueError::Backend(e.to_string()))?;

        Ok(size)
    }

    async fn pending_size(&self, queue: &str) -> QueueResult<usize> {
        self.size(queue).await
    }

    async fn delayed_size(&self, queue: &str) -> QueueResult<usize> {
        let mut conn = self.connection().await?;
        conn.zcard(self.delayed_key(queue))
            .await
            .map_err(|_| QueueError::Backend("Could not inspect delayed queue".into()))
    }

    async fn reserved_size(&self, queue: &str) -> QueueResult<usize> {
        // The same queue can have jobs reserved through either API during a rollout.
        let mut conn = self.connection().await?;
        let (processing, leased): (usize, usize) = redis::pipe()
            .atomic()
            .cmd("LLEN")
            .arg(self.processing_key(queue))
            .cmd("ZCARD")
            .arg(self.lease_key(queue))
            .query_async(&mut *conn)
            .await
            .map_err(|_| QueueError::Backend("Could not inspect reserved queue".into()))?;
        Ok(processing.saturating_add(leased))
    }

    async fn creation_time_of_oldest_pending_job(
        &self,
        queue: &str,
    ) -> QueueResult<Option<time::OffsetDateTime>> {
        // Producers use LPUSH. Workers take the tail via RPOP.
        let mut conn = self.connection().await?;
        let oldest: Option<Vec<u8>> = conn
            .lindex(self.queue_key(queue), -1)
            .await
            .map_err(|_| QueueError::Backend("Could not inspect pending queue".into()))?;
        oldest
            .map(|bytes| {
                JobMetadata::from_bytes(&bytes)
                    .map(|job| job.created_at)
                    .map_err(|_| QueueError::Backend("Invalid pending job metadata".into()))
            })
            .transpose()
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        let mut conn = self.connection().await?;

        let queue_key = self.queue_key(queue);
        let delayed_key = self.delayed_key(queue);
        let processing_key = self.processing_key(queue);
        let failed_key = self.failed_key(queue);
        let leases = self.lease_key(queue);

        // Delete all queue-related keys
        conn.del::<_, ()>(&[
            &queue_key,
            &delayed_key,
            &processing_key,
            &failed_key,
            &leases,
            &self.recovered_attempts_key(queue),
            &self.enqueue_owners_key(queue),
            &self.enqueue_timers_key(queue),
        ])
        .await
        .map_err(|e| QueueError::Backend(e.to_string()))?;

        tracing::info!(queue = %queue, "Queue cleared");

        Ok(())
    }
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
            if self.message == "worker retry" {
                return Err(QueueError::JobFailed("handler failure".into()));
            }
            Ok(())
        }

        fn job_type(&self) -> &'static str {
            "test_job"
        }
    }

    async fn create_test_queue(prefix: &str) -> RedisQueue {
        let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("Redis test service required");
        RedisQueue::new(&url, prefix).await.unwrap()
    }

    #[tokio::test]
    async fn redis_configuration_redacts_credentials_and_rejects_unverified_tls() {
        for url in [
            "rediss://user:secretvalue@localhost:6379/4#insecure",
            "redis://user:secretvalue@localhost:invalid/",
        ] {
            let config = crate::QueueConfig::redis(url, "orders");
            assert!(!format!("{config:?}").contains("secretvalue"));
            let Err(error) = config.build().await else {
                panic!("invalid Redis configuration was accepted");
            };
            assert!(matches!(error, QueueError::ConfigError(_)));
            assert!(!error.to_string().contains("secretvalue"));
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_push_and_reserve() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;

        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        let job_id = queue.push(metadata).await.unwrap();

        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_some());

        let reserved_metadata = reserved.unwrap();
        assert_eq!(reserved_metadata.id, job_id);
        assert_eq!(reserved_metadata.job_type, "test_job");
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_queue_size() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;

        assert_eq!(queue.size("default").await.unwrap(), 0);

        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        queue.push(metadata).await.unwrap();

        assert_eq!(queue.size("default").await.unwrap(), 1);
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_delayed_jobs() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;

        let job = TestJob {
            message: "delayed".to_string(),
        };

        let metadata = JobMetadata::new_delayed(&job, Duration::from_secs(2)).unwrap();
        queue.push(metadata).await.unwrap();

        // Should not be available immediately
        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_none());

        // Wait for delay
        tokio::time::sleep(Duration::from_secs(3)).await;

        // Should now be available
        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_some());
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_job_persistence() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;

        let job = TestJob {
            message: "persistent".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        queue.push(metadata).await.unwrap();

        // Create new queue instance (simulate restart)
        drop(queue);
        let queue = create_test_queue(&prefix).await;

        // Job should still be there
        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_some());
        assert_eq!(reserved.unwrap().job_type, "test_job");
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_retry_with_backoff() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;

        let job = TestJob {
            message: "retry".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();

        // First retry
        queue.retry(metadata.clone()).await.unwrap();
        assert_eq!(metadata.attempts, 0); // Not incremented until retry

        // Job should be delayed
        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_none()); // Not available yet due to backoff
        queue.clear("default").await.unwrap();
    }
    fn test_metadata(message: &str) -> JobMetadata {
        JobMetadata::new(&TestJob {
            message: message.into(),
        })
        .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_delayed_promotion_retains_source_on_backend_error() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let mut metadata = test_metadata("due");
        metadata.execute_at = Some(time::OffsetDateTime::now_utc() - time::Duration::seconds(1));
        let id = queue.push(metadata).await.unwrap();
        let mut conn = queue.connection().await.unwrap();
        let ready_key = queue.queue_key("default");
        let delayed_key = queue.delayed_key("default");
        conn.set::<_, _, ()>(&ready_key, "wrong type")
            .await
            .unwrap();

        assert!(matches!(
            queue.reserve("default").await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.zcard::<_, usize>(&delayed_key).await.unwrap(), 1);

        conn.del::<_, ()>(&ready_key).await.unwrap();
        assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, id);
        queue.complete(&id).await.unwrap();
        assert!(!conn.exists::<_, bool>(&delayed_key).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_failed_transfer_retains_reservation_on_backend_error() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let id = queue.push(test_metadata("dead letter")).await.unwrap();
        queue.reserve("default").await.unwrap().unwrap();
        let mut conn = queue.connection().await.unwrap();
        let failed_key = queue.failed_key("default");
        let processing_key = queue.processing_key("default");
        let job_key = queue.job_key(&id);
        conn.set::<_, _, ()>(&failed_key, "wrong type")
            .await
            .unwrap();

        assert!(matches!(
            queue.fail(&id, "failure").await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.llen::<_, usize>(&processing_key).await.unwrap(), 1);
        assert!(conn.exists::<_, bool>(&job_key).await.unwrap());

        conn.del::<_, ()>(&failed_key).await.unwrap();
        queue.fail(&id, "failure").await.unwrap();
        queue.fail(&id, "duplicate failure").await.unwrap();
        let failed: Vec<Vec<u8>> = conn.lrange(&failed_key, 0, -1).await.unwrap();
        assert_eq!(failed.len(), 1);
        let failed = JobMetadata::from_bytes(&failed[0]).unwrap();
        assert_eq!(failed.id, id);
        assert_eq!(failed.last_error.as_deref(), Some("failure"));
        assert_eq!(
            failed.deserialize::<TestJob>().unwrap().message,
            "dead letter"
        );
        assert!(!conn.exists::<_, bool>(&processing_key).await.unwrap());
        assert!(!conn.exists::<_, bool>(&job_key).await.unwrap());
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_retry_retains_reservation_on_backend_error() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let id = queue.push(test_metadata("retry blocked")).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        let mut conn = queue.connection().await.unwrap();
        let processing_key = queue.processing_key("default");
        let delayed_key = queue.delayed_key("default");
        let job_key = queue.job_key(&id);
        let before: Vec<u8> = conn.get(&job_key).await.unwrap();
        conn.set::<_, _, ()>(&delayed_key, "wrong type")
            .await
            .unwrap();

        assert!(matches!(
            queue.retry(reserved.clone()).await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.llen::<_, usize>(&processing_key).await.unwrap(), 1);
        assert_eq!(conn.get::<_, Vec<u8>>(&job_key).await.unwrap(), before);

        conn.del::<_, ()>(&delayed_key).await.unwrap();
        queue.retry(reserved).await.unwrap();
        assert!(!conn.exists::<_, bool>(&processing_key).await.unwrap());
        assert_eq!(conn.zcard::<_, usize>(&delayed_key).await.unwrap(), 1);
        queue.clear("default").await.unwrap();
        conn.del::<_, ()>(&job_key).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_concurrent_retry_uses_original_reserved_bytes() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let other_queue = create_test_queue(&prefix).await;
        let metadata = test_metadata("retry payload");
        let id = metadata.id.clone();
        let mut legacy = serde_json::to_value(metadata).unwrap();
        legacy.as_object_mut().unwrap().remove("handler_key");
        let legacy = serde_json::to_vec(&legacy).unwrap();
        let mut conn = queue.connection().await.unwrap();
        let job_key = queue.job_key(&id);
        conn.set::<_, _, ()>(&job_key, &legacy).await.unwrap();
        conn.lpush::<_, _, ()>(queue.queue_key("default"), &legacy)
            .await
            .unwrap();
        let mut reserved = queue.reserve("default").await.unwrap().unwrap();

        reserved.mark_error("worker error".into());
        let (first, second) =
            tokio::join!(queue.retry(reserved.clone()), other_queue.retry(reserved));
        first.unwrap();
        second.unwrap();
        assert_eq!(
            conn.llen::<_, usize>(queue.processing_key("default"))
                .await
                .unwrap(),
            0
        );
        let delayed_key = queue.delayed_key("default");
        let delayed: Vec<(Vec<u8>, f64)> =
            conn.zrange_withscores(&delayed_key, 0, -1).await.unwrap();
        assert_eq!(delayed.len(), 1);
        let (serialized, score) = &delayed[0];
        let retry = JobMetadata::from_bytes(serialized).unwrap();
        assert_eq!(retry.id, id);
        assert_eq!(retry.attempts, 1);
        assert_eq!(retry.last_error.as_deref(), Some("worker error"));
        assert_eq!(
            retry.deserialize::<TestJob>().unwrap().message,
            "retry payload"
        );
        assert!(*score > time::OffsetDateTime::now_utc().unix_timestamp() as f64 + 45.0);

        conn.zadd::<_, _, _, ()>(
            &delayed_key,
            serialized,
            time::OffsetDateTime::now_utc().unix_timestamp() - 1,
        )
        .await
        .unwrap();
        let retry = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(retry.id, id);
        assert_eq!(retry.attempts, 1);
        queue.complete(&id).await.unwrap();
        assert!(!conn.exists::<_, bool>(&job_key).await.unwrap());
        assert_eq!(
            conn.llen::<_, usize>(queue.processing_key("default"))
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_workers_reserve_due_jobs_once() {
        async fn work(queue: &RedisQueue) -> Vec<String> {
            let mut ids = Vec::new();
            for _ in 0..10 {
                let job = queue.reserve("default").await.unwrap().unwrap();
                queue.complete(&job.id).await.unwrap();
                ids.push(job.id);
            }
            ids
        }

        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let other_queue = create_test_queue(&prefix).await;
        let mut expected = Vec::new();
        for _ in 0..20 {
            let mut metadata = test_metadata("concurrent");
            metadata.execute_at =
                Some(time::OffsetDateTime::now_utc() - time::Duration::seconds(1));
            expected.push(queue.push(metadata).await.unwrap());
        }

        let (mut first, second) = tokio::join!(work(&queue), work(&other_queue));
        first.extend(second);
        first.sort_unstable();
        expected.sort_unstable();
        assert_eq!(first, expected);
        let mut conn = queue.connection().await.unwrap();
        let leftovers = [
            queue.queue_key("default"),
            queue.delayed_key("default"),
            queue.processing_key("default"),
        ];
        assert_eq!(conn.exists::<_, usize>(&leftovers).await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_reservation_restores_expired_job_metadata() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let id = queue.push(test_metadata("expired index")).await.unwrap();
        let mut conn = queue.connection().await.unwrap();
        let job_key = queue.job_key(&id);
        conn.del::<_, ()>(&job_key).await.unwrap();

        assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, id);
        queue.complete(&id).await.unwrap();
        assert!(!conn
            .exists::<_, bool>(queue.processing_key("default"))
            .await
            .unwrap());
        assert!(!conn.exists::<_, bool>(&job_key).await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_large_retry_backoff_is_representable() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix).await;
        let mut metadata = test_metadata("large retry");
        metadata.attempts = 58;
        metadata.max_retries = 100;
        let id = queue.push(metadata).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        queue.retry(reserved).await.unwrap();
        let mut conn = queue.connection().await.unwrap();
        let serialized: Vec<u8> = conn.get(queue.job_key(&id)).await.unwrap();
        let retry = JobMetadata::from_bytes(&serialized).unwrap();
        assert_eq!(retry.attempts, 59);
        assert!(
            retry.execute_at.unwrap() > time::OffsetDateTime::now_utc() + time::Duration::days(365)
        );
        queue.clear("default").await.unwrap();
        conn.del::<_, ()>(queue.job_key(&id)).await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_worker_retries_then_dead_letters_after_attempt_limit() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = std::sync::Arc::new(create_test_queue(&prefix).await);
        let worker = crate::Worker::new(queue.clone()).register::<TestJob>();
        let mut metadata = test_metadata("worker retry");
        metadata.max_retries = 1;
        let id = queue.push(metadata).await.unwrap();

        assert!(worker.work_once().await.unwrap());
        let mut conn = queue.connection().await.unwrap();
        let delayed_key = queue.delayed_key("default");
        let processing_key = queue.processing_key("default");
        let scheduled: Vec<Vec<u8>> = conn.zrange(&delayed_key, 0, -1).await.unwrap();
        assert_eq!(scheduled.len(), 1);
        let retry = JobMetadata::from_bytes(&scheduled[0]).unwrap();
        assert_eq!(retry.id, id);
        assert_eq!(retry.attempts, 1);
        assert!(retry.last_error.unwrap().contains("handler failure"));
        assert!(!conn.exists::<_, bool>(&processing_key).await.unwrap());

        conn.zadd::<_, _, _, ()>(
            &delayed_key,
            &scheduled[0],
            time::OffsetDateTime::now_utc().unix_timestamp() - 1,
        )
        .await
        .unwrap();
        assert!(worker.work_once().await.unwrap());
        let failed: Vec<Vec<u8>> = conn
            .lrange(queue.failed_key("default"), 0, -1)
            .await
            .unwrap();
        assert_eq!(failed.len(), 1);
        let failed = JobMetadata::from_bytes(&failed[0]).unwrap();
        assert_eq!(failed.id, id);
        assert_eq!(failed.attempts, 1);
        assert!(failed.last_error.unwrap().contains("handler failure"));
        let leftovers = [processing_key, delayed_key, queue.job_key(&id)];
        assert_eq!(conn.exists::<_, usize>(&leftovers).await.unwrap(), 0);
        queue.clear("default").await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_reclaimed_lease_rejects_every_stale_outcome() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let timeout = Duration::from_millis(50);
        let queue = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(timeout)
            .unwrap();
        let mut metadata = test_metadata("lease fencing");
        metadata.timeout_secs = 1;
        let id = queue.push(metadata).await.unwrap();
        let old_attempt = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(old_attempt.metadata().id, id);
        assert!(matches!(
            queue.complete(&id).await,
            Err(QueueError::ConfigError(_))
        ));
        drop(queue);

        let restarted = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(timeout)
            .unwrap();
        let new_attempt = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                if let Some(reservation) = restarted.reserve_job("default").await.unwrap() {
                    break reservation;
                }
            }
        })
        .await
        .expect("a restarted worker recovered the expired reservation");
        assert_eq!(new_attempt.metadata().id, id);
        assert_ne!(new_attempt.receipt, old_attempt.receipt);

        for outcome in [
            JobOutcome::Completed,
            JobOutcome::Failed("stale failure".into()),
            JobOutcome::Retry("stale retry".into()),
        ] {
            assert!(matches!(
                restarted.finish_job(old_attempt.clone(), outcome).await,
                Err(QueueError::JobNotFound(job_id)) if job_id == id
            ));
        }

        let mut conn = restarted.connection().await.unwrap();
        let leases = restarted.lease_key("default");
        assert_eq!(conn.zcard::<_, usize>(&leases).await.unwrap(), 1);
        assert_eq!(restarted.size("default").await.unwrap(), 0);
        assert!(!conn
            .exists::<_, bool>(restarted.failed_key("default"))
            .await
            .unwrap());
        assert!(!conn
            .exists::<_, bool>(restarted.delayed_key("default"))
            .await
            .unwrap());

        restarted
            .finish_job(new_attempt, JobOutcome::Completed)
            .await
            .unwrap();
        assert!(!conn.exists::<_, bool>(&leases).await.unwrap());
        assert!(!conn
            .exists::<_, bool>(restarted.job_key(&id))
            .await
            .unwrap());
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_lease_covers_long_handler_timeout() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(Duration::from_millis(50))
            .unwrap();
        let mut metadata = test_metadata("long handler");
        metadata.timeout_secs = 120;
        queue.push(metadata).await.unwrap();

        let mut conn = queue.connection().await.unwrap();
        let (before_secs, before_micros): (u64, u64) =
            redis::cmd("TIME").query_async(&mut conn).await.unwrap();
        let reservation = queue.reserve_job("default").await.unwrap().unwrap();
        let deadline: f64 = conn
            .zscore(
                queue.lease_key("default"),
                reservation.receipt.as_ref().unwrap(),
            )
            .await
            .unwrap();
        let before = before_secs as f64 * 1000.0 + before_micros as f64 / 1000.0;
        assert!(deadline - before >= 121_000.0);
        queue
            .finish_job(reservation, JobOutcome::Completed)
            .await
            .unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_worker_process_crash_recovers_lease() {
        const PREFIX_ENV: &str = "RF_QUEUE_CRASH_TEST_PREFIX";
        const TEST_NAME: &str = "redis::tests::test_redis_worker_process_crash_recovers_lease";
        let lease_timeout = Duration::from_millis(50);

        if let Ok(prefix) = std::env::var(PREFIX_ENV) {
            let queue = std::sync::Arc::new(
                create_test_queue(&prefix)
                    .await
                    .with_reservation_timeout(lease_timeout)
                    .unwrap(),
            );
            let worker = crate::Worker::new(queue.clone()).handle::<TestJob>(move |_| {
                let queue = queue.clone();
                Box::pin(async move {
                    let mut conn = queue.connection().await.unwrap();
                    conn.set::<_, _, ()>(format!("{}:handler-started", queue.prefix), true)
                        .await
                        .unwrap();
                    futures::future::pending().await
                })
            });
            worker.work_once().await.unwrap();
            panic!("the parent should terminate this worker while it is handling the job");
        }

        struct WorkerProcess(std::process::Child);
        impl Drop for WorkerProcess {
            fn drop(&mut self) {
                if matches!(self.0.try_wait(), Ok(None)) {
                    let _ = self.0.kill();
                    let _ = self.0.wait();
                }
            }
        }

        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(lease_timeout)
            .unwrap();
        let mut metadata = test_metadata("process crash");
        metadata.timeout_secs = 3;
        let id = queue.push(metadata).await.unwrap();
        let mut child = WorkerProcess(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST_NAME, "--ignored", "--nocapture"])
                .env(PREFIX_ENV, &prefix)
                .spawn()
                .unwrap(),
        );
        let mut conn = queue.connection().await.unwrap();
        let marker = format!("{prefix}:handler-started");
        tokio::time::timeout(Duration::from_secs(8), async {
            while !conn.exists::<_, bool>(&marker).await.unwrap() {
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "worker exited before starting the handler"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child worker reached its handler");
        assert_eq!(
            conn.zcard::<_, usize>(queue.lease_key("default"))
                .await
                .unwrap(),
            1
        );
        assert_eq!(queue.size("default").await.unwrap(), 0);

        child.0.kill().unwrap();
        assert!(!child.0.wait().unwrap().success());
        drop(queue);

        let restarted = std::sync::Arc::new(
            create_test_queue(&prefix)
                .await
                .with_reservation_timeout(lease_timeout)
                .unwrap(),
        );
        let handled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let handled_by_worker = handled.clone();
        let worker = crate::Worker::new(restarted.clone()).handle::<TestJob>(move |job| {
            let handled = handled_by_worker.clone();
            Box::pin(async move {
                assert_eq!(job.message, "process crash");
                handled.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
        });
        tokio::time::timeout(Duration::from_secs(8), async {
            while !worker.work_once().await.unwrap() {}
        })
        .await
        .expect("replacement worker processed the job");
        assert!(handled.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!conn
            .exists::<_, bool>(restarted.lease_key("default"))
            .await
            .unwrap());
        assert!(!conn
            .exists::<_, bool>(restarted.job_key(&id))
            .await
            .unwrap());
        conn.del::<_, ()>(&marker).await.unwrap();
    }
    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_leased_transitions_keep_receipt_on_destination_error() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(Duration::from_secs(90))
            .unwrap();
        let id = queue.push(test_metadata("leased retry")).await.unwrap();
        let reservation = queue.reserve_job("default").await.unwrap().unwrap();
        let mut conn = queue.connection().await.unwrap();
        let delayed_key = queue.delayed_key("default");
        let failed_key = queue.failed_key("default");
        let leases = queue.lease_key("default");

        conn.set::<_, _, ()>(&delayed_key, "wrong type")
            .await
            .unwrap();
        assert!(matches!(
            queue
                .finish_job(reservation.clone(), JobOutcome::Retry("transient".into()))
                .await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.zcard::<_, usize>(&leases).await.unwrap(), 1);
        conn.del::<_, ()>(&delayed_key).await.unwrap();

        queue
            .finish_job(reservation, JobOutcome::Retry("transient".into()))
            .await
            .unwrap();
        let delayed: Vec<Vec<u8>> = conn.zrange(&delayed_key, 0, -1).await.unwrap();
        assert_eq!(delayed.len(), 1);
        assert!(!conn.exists::<_, bool>(&leases).await.unwrap());
        conn.zadd::<_, _, _, ()>(&delayed_key, &delayed[0], 0)
            .await
            .unwrap();

        let retried = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(retried.metadata().id, id);
        assert_eq!(retried.metadata().attempts, 1);
        assert_eq!(retried.metadata().last_error.as_deref(), Some("transient"));
        conn.set::<_, _, ()>(&failed_key, "wrong type")
            .await
            .unwrap();
        assert!(matches!(
            queue
                .finish_job(retried.clone(), JobOutcome::Failed("permanent".into()))
                .await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.zcard::<_, usize>(&leases).await.unwrap(), 1);
        conn.del::<_, ()>(&failed_key).await.unwrap();

        queue
            .finish_job(retried, JobOutcome::Failed("permanent".into()))
            .await
            .unwrap();
        let failed: Vec<Vec<u8>> = conn.lrange(&failed_key, 0, -1).await.unwrap();
        assert_eq!(failed.len(), 1);
        let failed = JobMetadata::from_bytes(&failed[0]).unwrap();
        assert_eq!(failed.id, id);
        assert_eq!(failed.last_error.as_deref(), Some("permanent"));
        assert!(!conn.exists::<_, bool>(&leases).await.unwrap());
        assert!(!conn.exists::<_, bool>(queue.job_key(&id)).await.unwrap());
        queue.clear("default").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_lease_recovery_keeps_entry_when_ready_write_fails() {
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = create_test_queue(&prefix)
            .await
            .with_reservation_timeout(Duration::from_secs(90))
            .unwrap();
        let id = queue
            .push(test_metadata("leased requeue blocked"))
            .await
            .unwrap();
        let original = queue.reserve_job("default").await.unwrap().unwrap();
        let mut conn = queue.connection().await.unwrap();
        let leases = queue.lease_key("default");
        let ready = queue.queue_key("default");
        conn.zadd::<_, _, _, ()>(&leases, original.receipt.as_ref().unwrap(), 0)
            .await
            .unwrap();
        conn.set::<_, _, ()>(&ready, "wrong type").await.unwrap();

        assert!(matches!(
            queue.reserve_job("default").await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(conn.zcard::<_, usize>(&leases).await.unwrap(), 1);
        conn.del::<_, ()>(&ready).await.unwrap();

        let replacement = queue.reserve_job("default").await.unwrap().unwrap();
        assert_eq!(replacement.metadata().id, id);
        assert_ne!(replacement.receipt, original.receipt);
        queue
            .finish_job(replacement, JobOutcome::Completed)
            .await
            .unwrap();
    }
}
