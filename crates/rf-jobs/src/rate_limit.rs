//! Rate Limiting for Jobs
//!
//! Provides rate limiting capabilities using Redis-based sliding window algorithm.
//! Similar to Laravel's `Redis::throttle()`.
//!
//! # Example
//!
//! ```ignore
//! use rf_jobs::rate_limit::RateLimiter;
//! use std::time::Duration;
//!
//! let limiter = RateLimiter::new(queue_manager);
//!
//! // Allow 10 requests per 60 seconds
//! if limiter.allow("emails", 10, Duration::from_secs(60)).await? {
//!     // Execute job
//! } else {
//!     // Rate limit exceeded
//! }
//! ```

use crate::error::QueueError;
use crate::queue::QueueManager;
use redis::AsyncCommands;
use std::time::Duration;

struct WindowState {
    granted: u32,
    remaining: u32,
    wait_ms: u64,
}

fn validate_limit(max: u32, window: Duration) -> Result<u64, QueueError> {
    // A zero quota would make wait_for_slot loop forever. Redis Lua uses
    // doubles, so leave room for milliseconds since the Unix epoch as well.
    let ms = window.as_millis();
    if max == 0 || ms == 0 || ms >= 1_u128 << 52 {
        return Err(QueueError::InvalidConfig(
            "rate limits require a positive quota and a valid millisecond window".into(),
        ));
    }
    Ok(ms as u64)
}

/// Rate limiter using Redis sliding window algorithm
#[derive(Clone)]
pub struct RateLimiter {
    queue_manager: QueueManager,
}

impl RateLimiter {
    /// Create a new rate limiter
    pub fn new(queue_manager: QueueManager) -> Self {
        Self { queue_manager }
    }

    // Cleanup, grant and expire in one Redis operation. Every replica uses
    // the server clock, including when host clocks drift or keys expire.
    async fn update(
        &self,
        key: &str,
        request: u32,
        max: u32,
        window: Duration,
    ) -> Result<WindowState, QueueError> {
        const UPDATE: &str = r#"
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            local window = tonumber(ARGV[1])
            local limit = tonumber(ARGV[2])
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - window)
            local count = redis.call('ZCARD', KEYS[1])
            local granted = math.min(tonumber(ARGV[3]), math.max(0, limit - count))
            for i = 1, granted do
                redis.call('ZADD', KEYS[1], now, ARGV[4] .. ':' .. i)
            end
            if granted > 0 then redis.call('PEXPIRE', KEYS[1], window) end
            count = count + granted
            local wait = 0
            if count >= limit then
                local position = count - limit
                local entry = redis.call('ZRANGE', KEYS[1], position, position, 'WITHSCORES')
                wait = math.max(1, tonumber(entry[2]) + window - now)
            end
            return {granted, math.max(0, limit - count), wait}
        "#;
        let millis = validate_limit(max, window)?;
        let mut conn = self.queue_manager.connection().await?;
        let (granted, remaining, wait_ms) = redis::cmd("EVAL")
            .arg(UPDATE)
            .arg(1)
            .arg(format!("rate_limit:{key}"))
            .arg(millis)
            .arg(max)
            .arg(request)
            .arg(uuid::Uuid::new_v4().to_string())
            .query_async(&mut conn)
            .await?;
        Ok(WindowState {
            granted,
            remaining,
            wait_ms,
        })
    }

    /// Check if action is allowed under rate limit
    ///
    /// # Arguments
    ///
    /// * `key` - Unique identifier for the rate limit (e.g., "emails", "api_calls")
    /// * `max` - Maximum number of actions allowed in the time window
    /// * `window` - Time window duration
    ///
    /// # Returns
    ///
    /// `true` if action is allowed, `false` if rate limit exceeded
    pub async fn allow(&self, key: &str, max: u32, window: Duration) -> Result<bool, QueueError> {
        Ok(self.update(key, 1, max, window).await?.granted == 1)
    }

    /// Wait until rate limit allows the action
    ///
    /// This will block until a slot becomes available.
    pub async fn wait_for_slot(
        &self,
        key: &str,
        max: u32,
        window: Duration,
    ) -> Result<(), QueueError> {
        loop {
            let state = self.update(key, 1, max, window).await?;
            if state.granted == 1 {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(state.wait_ms.max(1))).await;
        }
    }

    /// Reset rate limit for a key
    pub async fn reset(&self, key: &str) -> Result<(), QueueError> {
        let mut conn = self.queue_manager.connection().await?;

        let redis_key = format!("rate_limit:{}", key);
        conn.del::<_, ()>(&redis_key).await?;

        Ok(())
    }

    /// Get remaining slots in the current window
    pub async fn remaining(
        &self,
        key: &str,
        max: u32,
        window: Duration,
    ) -> Result<u32, QueueError> {
        Ok(self.update(key, 0, max, window).await?.remaining)
    }

    /// Get time until next slot becomes available (in milliseconds)
    pub async fn retry_after(
        &self,
        key: &str,
        max: u32,
        window: Duration,
    ) -> Result<Option<u64>, QueueError> {
        let state = self.update(key, 0, max, window).await?;
        Ok((state.remaining == 0).then_some(state.wait_ms))
    }

    /// Attempt to acquire multiple slots at once
    ///
    /// Returns the number of slots acquired (may be less than requested)
    pub async fn acquire(
        &self,
        key: &str,
        count: u32,
        max: u32,
        window: Duration,
    ) -> Result<u32, QueueError> {
        // Bound work in each Redis script so large requests do not block
        // unrelated commands for the full batch. Count actual grants only.
        const BATCH: u32 = 1024;
        let mut total = 0;
        loop {
            let request = (count - total).min(BATCH);
            let grant = self.update(key, request, max, window).await?.granted;
            total += grant;
            if total == count || grant < request {
                return Ok(total);
            }
        }
    }
}

/// Extension trait for JobContext to provide rate limiting
pub trait RateLimitExt {
    /// Apply rate limit to job execution
    fn rate_limit(
        &self,
        limiter: &RateLimiter,
        key: &str,
        max: u32,
        window: Duration,
    ) -> impl std::future::Future<Output = Result<bool, QueueError>> + Send;

    /// Wait for rate limit slot
    fn wait_for_rate_limit(
        &self,
        limiter: &RateLimiter,
        key: &str,
        max: u32,
        window: Duration,
    ) -> impl std::future::Future<Output = Result<(), QueueError>> + Send;
}

impl RateLimitExt for crate::JobContext {
    async fn rate_limit(
        &self,
        limiter: &RateLimiter,
        key: &str,
        max: u32,
        window: Duration,
    ) -> Result<bool, QueueError> {
        limiter.allow(key, max, window).await
    }

    async fn wait_for_rate_limit(
        &self,
        limiter: &RateLimiter,
        key: &str,
        max: u32,
        window: Duration,
    ) -> Result<(), QueueError> {
        limiter.wait_for_slot(key, max, window).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn invalid_limits_are_rejected_before_opening_a_connection() {
        assert!(validate_limit(0, Duration::from_secs(30)).is_err());
        assert!(validate_limit(2, Duration::from_nanos(1)).is_err());
        assert!(validate_limit(4, Duration::MAX).is_err());
        assert_eq!(validate_limit(8, Duration::from_millis(21)).unwrap(), 21);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires RF_JOBS_TEST_REDIS_URL on a disposable Redis server"]
    async fn concurrent_workers_share_one_quota_and_count_actual_grants() {
        let url = std::env::var("RF_JOBS_TEST_REDIS_URL").unwrap();
        let first = RateLimiter::new(QueueManager::new(&url).await.unwrap());
        let second = RateLimiter::new(QueueManager::new(&url).await.unwrap());
        let key = uuid::Uuid::new_v4().to_string();
        let window = Duration::from_secs(60);
        let start = Arc::new(tokio::sync::Barrier::new(40));
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..40 {
            let worker = if index % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            let key = key.clone();
            let start = start.clone();
            tasks.spawn(async move {
                start.wait().await;
                if index % 3 == 0 {
                    u32::from(worker.allow(&key, 11, window).await.unwrap())
                } else {
                    worker.acquire(&key, 3, 11, window).await.unwrap()
                }
            });
        }
        let mut granted = 0;
        while let Some(result) = tasks.join_next().await {
            granted += result.unwrap();
        }
        assert_eq!(granted, 11);
        assert_eq!(second.remaining(&key, 11, window).await.unwrap(), 0);
        assert!(!first.allow(&key, 11, window).await.unwrap());
        assert!((1..=60000).contains(&second.retry_after(&key, 11, window).await.unwrap().unwrap()));
        first.reset(&key).await.unwrap();
        assert_eq!(second.remaining(&key, 11, window).await.unwrap(), 11);
        assert_eq!(second.retry_after(&key, 11, window).await.unwrap(), None);
        assert_eq!(first.acquire(&key, 1100, 1050, window).await.unwrap(), 1050);
        assert_eq!(second.acquire(&key, 100, 1050, window).await.unwrap(), 0);
        first.reset(&key).await.unwrap();
        let short = Duration::from_millis(100);
        assert!(first.allow(&key, 1, short).await.unwrap());
        tokio::time::timeout(Duration::from_secs(3), second.wait_for_slot(&key, 1, short))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            second.wait_for_slot(&key, 0, window).await,
            Err(QueueError::InvalidConfig(_))
        ));
        first.reset(&key).await.unwrap();
    }
}
