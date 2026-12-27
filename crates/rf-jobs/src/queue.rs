//! Queue management with Redis backend.
//!
//! Every method in this module requires a live Redis connection.  For an
//! in-process alternative (useful in tests or offline development) see the
//! `rf-queue` crate (`MemoryQueue` / `Worker` / `Jobs` facade).

use crate::error::QueueError;
use crate::job::{FailedJob, Job, JobPayload};
use crate::routing::JobRouter;
use deadpool_redis::{Config, Pool, Runtime};
use parking_lot::RwLock;
use redis::AsyncCommands;
use rf_async_bridge::AsyncBridge;
use serde_json;
use std::time::Duration;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};
use uuid::Uuid;

/// Queue priority levels
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueuePriority {
    High,
    Default,
    Low,
}

impl QueuePriority {
    /// Get the queue name suffix for this priority
    pub fn suffix(&self) -> &str {
        match self {
            QueuePriority::High => "high",
            QueuePriority::Default => "default",
            QueuePriority::Low => "low",
        }
    }

    /// Get priority order (lower number = higher priority)
    pub fn order(&self) -> u8 {
        match self {
            QueuePriority::High => 0,
            QueuePriority::Default => 1,
            QueuePriority::Low => 2,
        }
    }
}

/// Queue manager for job dispatching and retrieval
#[derive(Clone)]
pub struct QueueManager {
    pool: Pool,
    connections: Arc<RwLock<HashMap<String, Pool>>>,
    selected: Option<Arc<str>>,
}

const DEFAULT_CONNECTION: &str = "default";
const FAILED_QUEUE_KEY: &str = "queue:failed";
const MAX_PAGE_SIZE: usize = 100;

pub(crate) struct PreparedDispatch {
    manager: QueueManager,
    payload: JobPayload,
}

impl PreparedDispatch {
    pub(crate) fn into_parts(self) -> (QueueManager, JobPayload) {
        (self.manager, self.payload)
    }

    pub(crate) async fn enqueue(mut self, delay: Option<Duration>) -> Result<Uuid, QueueError> {
        let id = self.payload.id;
        if let Some(delay) = delay {
            self.payload.available_at = available_after(delay)?;
            self.manager.push_to_delayed_queue(self.payload).await?;
        } else {
            let queue = self.payload.queue.clone();
            self.manager.push_to_queue(&queue, self.payload).await?;
        }
        Ok(id)
    }
}

pub(crate) fn available_after(
    delay: Duration,
) -> Result<chrono::DateTime<chrono::Utc>, QueueError> {
    let invalid = || QueueError::InvalidConfig("Invalid delay duration".into());
    let delay = chrono::Duration::from_std(delay).map_err(|_| invalid())?;
    chrono::Utc::now()
        .checked_add_signed(delay)
        .ok_or_else(invalid)
}

fn make_pool(redis_url: &str) -> Result<Pool, QueueError> {
    let info = rf_tls::redis::connection_info(redis_url).map_err(QueueError::ConnectionError)?;
    Config::from_connection_info(info)
        .create_pool(Some(Runtime::Tokio1))
        .map_err(|error| {
            QueueError::ConnectionError(redis::RedisError::from((
                redis::ErrorKind::IoError,
                "Pool creation failed",
                error.to_string(),
            )))
        })
}

fn validate_ready_queue(queue: &str) -> Result<(), QueueError> {
    if queue.trim().is_empty()
        || queue.chars().any(char::is_control)
        || matches!(queue, "delayed" | "failed")
    {
        return Err(QueueError::InvalidConfig(format!(
            "Invalid or reserved job queue {queue:?}"
        )));
    }
    Ok(())
}

fn page_range(offset: usize, limit: usize) -> Result<(i64, i64), QueueError> {
    if !(1..=MAX_PAGE_SIZE).contains(&limit) {
        return Err(QueueError::InvalidConfig(
            "Job queue page limit must be between 1 and 100".into(),
        ));
    }
    let out_of_range = || QueueError::InvalidConfig("Job queue page offset is out of range".into());
    let start = i64::try_from(offset).map_err(|_| out_of_range())?;
    let end = offset
        .checked_add(limit - 1)
        .and_then(|end| i64::try_from(end).ok())
        .ok_or_else(out_of_range)?;
    Ok((start, end))
}

fn page_connection_error(kind: redis::ErrorKind) -> QueueError {
    QueueError::ConnectionError(redis::RedisError::from((
        kind,
        "Could not read job queue page",
    )))
}

pub(crate) fn queue_bridge() -> &'static AsyncBridge {
    static BRIDGE: LazyLock<AsyncBridge> = LazyLock::new(AsyncBridge::new);
    &BRIDGE
}

impl QueueManager {
    /// Create new queue manager
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rf_jobs::QueueManager;
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let manager = QueueManager::new("redis://localhost:6379").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(redis_url: &str) -> Result<Self, QueueError> {
        let pool = make_pool(redis_url)?;
        let connections = Arc::new(RwLock::new(HashMap::from([(
            DEFAULT_CONNECTION.into(),
            pool.clone(),
        )])));
        Ok(Self {
            pool,
            connections,
            selected: None,
        })
    }

    /// Register a Redis URL under a case-sensitive name on this manager and its clones.
    ///
    /// The constructor's connection is always named `default`. Connection names
    /// cannot be reused. The Redis pool connects on first use.
    pub fn register_connection(&self, name: &str, redis_url: &str) -> Result<(), QueueError> {
        if name.is_empty() || name.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(QueueError::InvalidConfig(format!(
                "Invalid Redis job connection name {name:?}"
            )));
        }
        let mut connections = self.connections.write();
        match connections.entry(name.into()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(make_pool(redis_url)?);
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(_) => Err(QueueError::InvalidConfig(
                format!("Redis job connection {name:?} is already registered"),
            )),
        }
    }

    /// Get a manager explicitly bound to a registered connection, including `default`.
    ///
    /// All dispatch and worker operations on the returned manager use that Redis
    /// connection. Class routes still provide default queue names.
    pub fn for_connection(&self, name: &str) -> Result<Self, QueueError> {
        let pool = self.connections.read().get(name).cloned().ok_or_else(|| {
            QueueError::InvalidConfig(format!("Unknown Redis job connection {name:?}"))
        })?;
        Ok(Self {
            pool,
            connections: Arc::clone(&self.connections),
            selected: Some(Arc::from(name)),
        })
    }

    /// The Redis connection used by pop, delayed promotion, and other direct operations.
    pub fn connection_name(&self) -> &str {
        self.selected.as_deref().unwrap_or(DEFAULT_CONNECTION)
    }

    pub(crate) fn validate_group_connections<'a>(
        &self,
        jobs: impl Iterator<Item = &'a str>,
    ) -> Result<(), QueueError> {
        if self.selected.is_none() {
            for job_type in jobs {
                if let Some(name) = JobRouter::resolve(job_type).and_then(|route| route.connection)
                {
                    if name != DEFAULT_CONNECTION {
                        self.for_connection(&name)?;
                        return Err(QueueError::InvalidConfig(format!(
                            "Job {job_type:?} routes to {name:?}; select the batch or chain connection explicitly"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn connection(&self) -> Result<deadpool_redis::Connection, QueueError> {
        let pool = self.pool.clone();
        queue_bridge()
            .run(async move {
                pool.get().await.map_err(|error| {
                    QueueError::ConnectionError(redis::RedisError::from((
                        redis::ErrorKind::IoError,
                        "Failed to get connection",
                        error.to_string(),
                    )))
                })
            })
            .await
    }

    pub(crate) fn prepare_dispatch<J: Job>(
        &self,
        job: J,
        queue: Option<&str>,
        priority: Option<QueuePriority>,
    ) -> Result<PreparedDispatch, QueueError> {
        let route = JobRouter::resolve(std::any::type_name::<J>());
        let manager = match (
            self.selected.as_ref(),
            route.as_ref().and_then(|route| route.connection.as_deref()),
        ) {
            (None, Some(connection)) => self.for_connection(connection)?,
            _ => self.clone(),
        };
        let mut payload = JobPayload::new(job)?;
        let base_queue = queue
            .or_else(|| route.as_ref().map(|route| route.queue.as_str()))
            .unwrap_or(&payload.queue);
        validate_ready_queue(base_queue)?;
        payload.queue = match priority {
            Some(priority) => format!("{base_queue}:{}", priority.suffix()),
            None => base_queue.to_owned(),
        };
        Ok(PreparedDispatch { manager, payload })
    }

    /// Dispatch using the job's class route and queue default.
    pub async fn dispatch<J: Job>(&self, job: J) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, None, None)?.enqueue(None).await
    }

    /// Dispatch to an explicit queue using the selected or class-routed connection.
    pub async fn dispatch_to<J: Job>(&self, job: J, queue: &str) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, Some(queue), None)?
            .enqueue(None)
            .await
    }

    /// Dispatch a delayed job using its class route and queue default.
    pub async fn dispatch_later<J: Job>(
        &self,
        job: J,
        delay: Duration,
    ) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, None, None)?
            .enqueue(Some(delay))
            .await
    }

    /// Dispatch a delayed job to an explicit queue on the selected or class-routed connection.
    pub async fn dispatch_later_to<J: Job>(
        &self,
        job: J,
        queue: &str,
        delay: Duration,
    ) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, Some(queue), None)?
            .enqueue(Some(delay))
            .await
    }

    /// Dispatch to an explicit queue with priority on the selected or class-routed connection.
    pub async fn dispatch_on<J: Job>(
        &self,
        job: J,
        queue: &str,
        priority: QueuePriority,
    ) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, Some(queue), Some(priority))?
            .enqueue(None)
            .await
    }

    /// Dispatch using the priority suffix on the job's routed or default queue.
    pub async fn dispatch_with_priority<J: Job>(
        &self,
        job: J,
        priority: QueuePriority,
    ) -> Result<Uuid, QueueError> {
        self.prepare_dispatch(job, None, Some(priority))?
            .enqueue(None)
            .await
    }

    /// Push raw job payload to queue
    ///
    /// Preserves the supplied payload and attempt counter.
    pub async fn push_raw(&self, queue: &str, mut payload: JobPayload) -> Result<(), QueueError> {
        payload.queue = queue.to_owned();
        self.push_to_queue(queue, payload).await
    }

    /// Push job payload to queue
    pub(crate) async fn push_to_queue(
        &self,
        queue: &str,
        payload: JobPayload,
    ) -> Result<(), QueueError> {
        validate_ready_queue(queue)?;
        let mut conn = self.connection().await?;

        let queue_key = format!("queue:{}", queue);
        let json = serde_json::to_string(&payload)?;

        conn.rpush::<_, _, ()>(&queue_key, json).await?;

        Ok(())
    }

    /// Push job to delayed queue (sorted set by available_at)
    pub(crate) async fn push_to_delayed_queue(
        &self,
        payload: JobPayload,
    ) -> Result<(), QueueError> {
        validate_ready_queue(&payload.queue)?;
        let mut conn = self.connection().await?;

        let json = serde_json::to_string(&payload)?;
        // Keep scores in Unix seconds so jobs written by earlier workers still work.
        let score = payload.available_at.timestamp_millis() as f64 / 1000.0;

        conn.zadd::<_, _, _, ()>("queue:delayed", json, score)
            .await?;

        Ok(())
    }

    /// Pop job from queue (blocking)
    pub async fn pop(
        &self,
        queue: &str,
        timeout: Duration,
    ) -> Result<Option<JobPayload>, QueueError> {
        let mut conn = self.connection().await?;

        let queue_key = format!("queue:{}", queue);

        // Use BLPOP for blocking pop
        let result: Option<(String, String)> =
            conn.blpop(&queue_key, timeout.as_secs_f64()).await?;

        match result {
            Some((_key, json)) => {
                let payload: JobPayload = serde_json::from_str(&json)?;
                Ok(Some(payload))
            }
            None => Ok(None),
        }
    }

    /// Pop job from queue with priority support (blocking)
    ///
    /// Tries to pop from high priority first, then default, then low
    pub async fn pop_with_priority(
        &self,
        queue: &str,
        timeout: Duration,
    ) -> Result<Option<JobPayload>, QueueError> {
        let mut conn = self.connection().await?;

        // Build queue keys in priority order
        let queue_keys = vec![
            format!("queue:{}:high", queue),
            format!("queue:{}:default", queue),
            format!("queue:{}:low", queue),
        ];

        // Use BLPOP with multiple keys (Redis pops from first non-empty queue)
        let result: Option<(String, String)> =
            conn.blpop(&queue_keys, timeout.as_secs_f64()).await?;

        match result {
            Some((_key, json)) => {
                let payload: JobPayload = serde_json::from_str(&json)?;
                Ok(Some(payload))
            }
            None => Ok(None),
        }
    }

    /// Pop job from queue (non-blocking)
    pub async fn pop_nowait(&self, queue: &str) -> Result<Option<JobPayload>, QueueError> {
        let mut conn = self.connection().await?;

        let queue_key = format!("queue:{}", queue);
        let result: Option<String> = conn.lpop(&queue_key, None).await?;

        match result {
            Some(json) => {
                let payload: JobPayload = serde_json::from_str(&json)?;
                Ok(Some(payload))
            }
            None => Ok(None),
        }
    }

    /// Move delayed jobs that are now available
    pub async fn move_delayed_jobs(&self) -> Result<u64, QueueError> {
        let mut conn = self.connection().await?;

        let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
        const BATCH_SIZE: isize = 128;
        let promote = redis::Script::new(
            "
            local score = redis.call('ZSCORE', KEYS[1], ARGV[1])
            if not score or tonumber(score) > tonumber(ARGV[2]) then
                return 0
            end
            redis.call('RPUSH', KEYS[2], ARGV[1])
            redis.call('ZREM', KEYS[1], ARGV[1])
            return 1
            ",
        );

        let mut moved = 0;
        loop {
            let jobs: Vec<String> = conn
                .zrangebyscore_limit("queue:delayed", "-inf", now, 0, BATCH_SIZE)
                .await?;
            let len = jobs.len();
            for json in jobs {
                let payload: JobPayload = serde_json::from_str(&json)?;
                validate_ready_queue(&payload.queue)?;
                moved += promote
                    .key("queue:delayed")
                    .key(format!("queue:{}", payload.queue))
                    .arg(json)
                    .arg(now)
                    .invoke_async::<u64>(&mut conn)
                    .await?;
            }
            if len < BATCH_SIZE as usize {
                return Ok(moved);
            }
        }
    }

    /// Get queue size
    pub async fn size(&self, queue: &str) -> Result<u64, QueueError> {
        let mut conn = self.connection().await?;

        let queue_key = format!("queue:{}", queue);
        let size: u64 = conn.llen(&queue_key).await?;

        Ok(size)
    }

    /// Read a ready-queue page on this connection without reserving jobs.
    ///
    /// Jobs are returned in FIFO order, starting with the next job a worker
    /// would pop from this exact list. The count and page share a Redis
    /// transaction. An offset past the end returns an empty page. The limit
    /// must be 1–100, and the inclusive end index must fit a Redis integer.
    /// A malformed record invalidates the page without exposing its contents
    /// in the error. Results contain full payloads for trusted framework code.
    pub async fn ready_page(
        &self,
        queue: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(u64, Vec<JobPayload>), QueueError> {
        validate_ready_queue(queue)
            .map_err(|_| QueueError::InvalidConfig("Invalid or reserved job queue".into()))?;
        self.list_page(&format!("queue:{queue}"), offset, limit)
            .await
    }

    /// Clear queue
    pub async fn clear(&self, queue: &str) -> Result<(), QueueError> {
        let mut conn = self.connection().await?;

        let queue_key = format!("queue:{}", queue);
        conn.del::<_, ()>(&queue_key).await?;

        Ok(())
    }

    /// Add job to failed queue
    pub async fn add_failed_job(
        &self,
        payload: JobPayload,
        error: String,
    ) -> Result<(), QueueError> {
        let mut conn = self.connection().await?;

        let failed = FailedJob::new(payload, error);
        let json = serde_json::to_string(&failed)?;

        conn.rpush::<_, _, ()>(FAILED_QUEUE_KEY, json).await?;

        Ok(())
    }

    /// Get failed jobs
    pub async fn failed_jobs(&self) -> Result<Vec<FailedJob>, QueueError> {
        let mut conn = self.connection().await?;

        let jobs: Vec<String> = conn.lrange(FAILED_QUEUE_KEY, 0, -1).await?;

        jobs.into_iter()
            .map(|s| serde_json::from_str(&s).map_err(Into::into))
            .collect()
    }

    /// Read a failed-job page on this connection, oldest stored record first.
    ///
    /// Count and page share a Redis transaction. The same limits, error
    /// redaction and full-payload rules as [`Self::ready_page`] apply.
    /// Separate requests observe separate snapshots.
    pub async fn failed_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<(u64, Vec<FailedJob>), QueueError> {
        self.list_page(FAILED_QUEUE_KEY, offset, limit).await
    }

    async fn list_page<T: serde::de::DeserializeOwned>(
        &self,
        key: &str,
        offset: usize,
        limit: usize,
    ) -> Result<(u64, Vec<T>), QueueError> {
        let (start, end) = page_range(offset, limit)?;
        let mut conn = self
            .connection()
            .await
            .map_err(|_| page_connection_error(redis::ErrorKind::IoError))?;

        let (total, entries): (u64, Vec<Vec<u8>>) = redis::pipe()
            .atomic()
            .cmd("LLEN")
            .arg(key)
            .cmd("LRANGE")
            .arg(key)
            .arg(start)
            .arg(end)
            .query_async(&mut conn)
            .await
            .map_err(|error| page_connection_error(error.kind()))?;

        let page = entries
            .into_iter()
            .map(|raw| {
                serde_json::from_slice(&raw).map_err(|_| {
                    QueueError::SerializationError(serde::de::Error::custom(
                        "Malformed record in job queue page",
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok((total, page))
    }

    /// Retry a failed job on this manager's Redis connection and its recorded queue.
    ///
    /// Requires Redis 7 or later and permission to read and remove the failed
    /// entry and append to the ready queue. An older server returns an error
    /// before modifying either queue. A concurrent retry or forget of the
    /// same entry can win, in which case this call returns `JobNotFound`.
    pub async fn retry_failed(&self, job_id: Uuid) -> Result<(), QueueError> {
        static RETRY: LazyLock<redis::Script> = LazyLock::new(|| {
            redis::Script::new(
                r#"
                if not redis.acl_check_cmd then
                    return redis.error_reply('ERR retry_failed requires Redis 7 or later')
                end

                local matches = redis.call('LPOS', KEYS[1], ARGV[1], 'COUNT', 2)
                if #matches == 0 then
                    return 0
                end
                if #matches > 1 then
                    return redis.error_reply('ERR duplicate failed job entry')
                end

                if not redis.acl_check_cmd('LREM', KEYS[1], 1, ARGV[1])
                    or not redis.acl_check_cmd('RPUSH', KEYS[2], ARGV[2]) then
                    return redis.error_reply('NOPERM retry_failed needs LREM and RPUSH permissions')
                end

                -- Redis scripts do not roll back commands on error. Append
                -- first so a bad ready key or a failed push leaves the
                -- original entry available. Membership and LREM permission
                -- are already checked, with no other command interleaved.
                redis.call('RPUSH', KEYS[2], ARGV[2])
                return redis.call('LREM', KEYS[1], 1, ARGV[1])
                "#,
            )
        });

        let mut conn = self.connection().await?;
        let (stored, failed) = Self::find_failed_record(&mut conn, job_id).await?;
        let mut payload = failed.payload;
        validate_ready_queue(&payload.queue)?;
        let destination = format!("queue:{}", payload.queue);
        payload.attempt = 0;
        let ready = serde_json::to_string(&payload)?;

        let removed = RETRY
            .key(FAILED_QUEUE_KEY)
            .key(destination)
            .arg(stored)
            .arg(ready)
            .invoke_async::<u64>(&mut conn)
            .await?;
        if removed == 0 {
            Err(QueueError::JobNotFound(job_id))
        } else {
            Ok(())
        }
    }

    /// Forget a failed job on this manager's Redis connection.
    ///
    /// Returns `JobNotFound` if the job is missing or another operation
    /// already consumed its failed entry.
    pub async fn forget_failed(&self, job_id: Uuid) -> Result<(), QueueError> {
        let mut conn = self.connection().await?;
        let (stored, _) = Self::find_failed_record(&mut conn, job_id).await?;
        let removed: u64 = conn.lrem(FAILED_QUEUE_KEY, 1, stored).await?;
        if removed == 0 {
            Err(QueueError::JobNotFound(job_id))
        } else {
            Ok(())
        }
    }

    async fn find_failed_record(
        conn: &mut deadpool_redis::Connection,
        job_id: Uuid,
    ) -> Result<(String, FailedJob), QueueError> {
        let entries: Vec<String> = conn.lrange(FAILED_QUEUE_KEY, 0, -1).await?;
        let mut record = None;
        for raw in entries {
            let failed: FailedJob = serde_json::from_str(&raw)?;
            if failed.payload.id == job_id && record.replace((raw, failed)).is_some() {
                return Err(QueueError::InvalidConfig(format!(
                    "Multiple failed entries have job ID {job_id}"
                )));
            }
        }
        record.ok_or(QueueError::JobNotFound(job_id))
    }

    /// Clear failed jobs
    pub async fn clear_failed(&self) -> Result<(), QueueError> {
        let mut conn = self.connection().await?;

        conn.del::<_, ()>(FAILED_QUEUE_KEY).await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::JobRouter;
    use crate::routing::ROUTE_TEST_GUARD;
    use crate::Job;
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestJob {
        value: i32,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self, _ctx: crate::JobContext) -> crate::JobResult {
            Ok(())
        }

        fn queue(&self) -> &str {
            "default"
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct RoutedTestJob {
        value: i32,
    }

    #[async_trait]
    impl Job for RoutedTestJob {
        async fn handle(&self, _ctx: crate::JobContext) -> crate::JobResult {
            Ok(())
        }

        fn queue(&self) -> &str {
            "default"
        }
    }

    #[tokio::test]
    async fn test_queue_dispatch() {
        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = QueueManager::new(&url).await.unwrap();

        let job = TestJob { value: 42 };
        let job_id = manager.dispatch(job).await.unwrap();

        assert!(!job_id.is_nil());
    }

    #[tokio::test]
    async fn test_queue_size() {
        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = QueueManager::new(&url).await.unwrap();

        let name = format!("test-size-{}", Uuid::new_v4());
        manager
            .dispatch_to(TestJob { value: 42 }, &name)
            .await
            .unwrap();
        assert_eq!(manager.size(&name).await.unwrap(), 1);
        manager.clear(&name).await.unwrap();
    }

    #[tokio::test]
    async fn test_queue_pop() {
        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = QueueManager::new(&url).await.unwrap();

        let name = format!("test-pop-{}", Uuid::new_v4());
        manager
            .dispatch_to(TestJob { value: 42 }, &name)
            .await
            .unwrap();
        let payload = manager.pop_nowait(&name).await.unwrap();
        assert!(payload.is_some());
    }

    #[tokio::test]
    async fn test_dispatch_lands_in_routed_queue() {
        let _guard = ROUTE_TEST_GUARD.lock().await;
        JobRouter::clear();

        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = QueueManager::new(&url).await.unwrap();
        manager.clear("routed-q").await.unwrap();

        JobRouter::route::<RoutedTestJob>("routed-q");

        let job = RoutedTestJob { value: 42 };
        manager.dispatch(job).await.unwrap();

        // The routed queue received the job; the default queue did not.
        assert_eq!(manager.size("routed-q").await.unwrap(), 1);

        let payload = manager.pop_nowait("routed-q").await.unwrap();
        assert!(payload.is_some());
        assert_eq!(payload.unwrap().queue, "routed-q");

        JobRouter::clear();
    }

    #[tokio::test]
    async fn test_dispatch_to_overrides_route() {
        let _guard = ROUTE_TEST_GUARD.lock().await;
        JobRouter::clear();

        let Some(url) = crate::live_redis_url() else {
            return;
        };
        let manager = QueueManager::new(&url).await.unwrap();
        manager.clear("routed-q").await.unwrap();
        manager.clear("explicit-q").await.unwrap();

        // Even with a route registered, an explicit `dispatch_to` wins.
        JobRouter::route::<RoutedTestJob>("routed-q");

        let job = RoutedTestJob { value: 7 };
        manager.dispatch_to(job, "explicit-q").await.unwrap();

        assert_eq!(manager.size("explicit-q").await.unwrap(), 1);
        assert_eq!(manager.size("routed-q").await.unwrap(), 0);
        manager.clear("explicit-q").await.unwrap();

        JobRouter::clear();
    }
}
