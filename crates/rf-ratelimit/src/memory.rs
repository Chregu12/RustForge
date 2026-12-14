//! In-memory rate limiter for development and testing

use crate::{LimitInfo, LimitResult, RateLimitConfig, RateLimitError, RateLimiter};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// In-memory rate limiter
///
/// Uses sliding window algorithm with timestamps stored in memory.
/// Not suitable for distributed systems - use RedisRateLimiter for production.
#[derive(Clone)]
pub struct MemoryRateLimiter {
    state: Arc<Mutex<HashMap<String, Vec<i64>>>>,
    config: RateLimitConfig,
}

impl MemoryRateLimiter {
    /// Create new memory rate limiter
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(HashMap::new())),
            config,
        }
    }

    /// Clear all state (for testing)
    pub fn clear(&self) {
        self.state.lock().unwrap().clear();
    }

    /// Get number of tracked keys
    pub fn key_count(&self) -> usize {
        self.state.lock().unwrap().len()
    }
}

#[async_trait]
impl RateLimiter for MemoryRateLimiter {
    async fn check(&self, key: &str) -> Result<LimitResult, RateLimitError> {
        let full_key = format!("{}:{}", self.config.key_prefix, key);
        let now = jiff::Timestamp::now();
        let window_start = now
            - jiff::SignedDuration::try_from(self.config.window)
                .map_err(|_| RateLimitError::InvalidConfig("Invalid window duration".into()))?;

        let mut state = self.state.lock().unwrap();
        let timestamps = state.entry(full_key.clone()).or_insert_with(Vec::new);

        // Remove old timestamps outside window
        timestamps.retain(|&ts| ts > window_start.as_millisecond());

        let count = timestamps.len() as u64;
        let allowed = count < self.config.max_requests;

        if allowed {
            // Add current timestamp
            timestamps.push(now.as_millisecond());
        }

        let remaining = if count >= self.config.max_requests {
            0
        } else {
            self.config.max_requests - count - (if allowed { 1 } else { 0 })
        };

        let reset_at = now
            + jiff::SignedDuration::try_from(self.config.window)
                .map_err(|_| RateLimitError::InvalidConfig("Invalid window duration".into()))?;

        let retry_after = if !allowed {
            Some(self.config.window.as_secs())
        } else {
            None
        };

        tracing::debug!(
            key = %key,
            allowed = %allowed,
            remaining = %remaining,
            count = %count,
            "Rate limit check"
        );

        Ok(LimitResult {
            allowed,
            limit: self.config.max_requests,
            remaining,
            reset_after: self.config.window.as_secs(),
            reset_at,
            retry_after,
        })
    }

    async fn reset(&self, key: &str) -> Result<(), RateLimitError> {
        let full_key = format!("{}:{}", self.config.key_prefix, key);
        self.state.lock().unwrap().remove(&full_key);

        tracing::debug!(key = %key, "Rate limit reset");

        Ok(())
    }

    /// Peek at the current rate-limit state **without** consuming quota.
    ///
    /// Unlike `check`, `info` does NOT add a timestamp entry.  It only prunes
    /// expired timestamps (harmless housekeeping) and returns the current
    /// remaining capacity.  Calling `info` any number of times does not affect
    /// how many real requests the client can make.
    async fn info(&self, key: &str) -> Result<LimitInfo, RateLimitError> {
        let full_key = format!("{}:{}", self.config.key_prefix, key);
        let now = jiff::Timestamp::now();
        let window_start = now
            - jiff::SignedDuration::try_from(self.config.window)
                .map_err(|_| RateLimitError::InvalidConfig("Invalid window duration".into()))?;

        let mut state = self.state.lock().unwrap();
        let timestamps = state.entry(full_key).or_insert_with(Vec::new);

        // Prune expired entries (housekeeping — no new timestamp is recorded).
        timestamps.retain(|&ts| ts > window_start.as_millisecond());

        let count = timestamps.len() as u64;
        let remaining = self.config.max_requests.saturating_sub(count);

        let reset_at = now
            + jiff::SignedDuration::try_from(self.config.window)
                .map_err(|_| RateLimitError::InvalidConfig("Invalid window duration".into()))?;

        tracing::debug!(
            key = %key,
            remaining = %remaining,
            count = %count,
            "Rate limit info (peek, non-mutating)"
        );

        Ok(LimitInfo {
            limit: self.config.max_requests,
            remaining,
            reset_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_memory_rate_limiter_allows_within_limit() {
        let config = RateLimitConfig::per_minute(5);
        let limiter = MemoryRateLimiter::new(config);

        // First 5 requests should be allowed
        for i in 0..5 {
            let result = limiter.check("test").await.unwrap();
            assert!(result.allowed, "Request {} should be allowed", i + 1);
            assert_eq!(result.limit, 5);
            assert_eq!(result.remaining, 4 - i);
        }
    }

    #[tokio::test]
    async fn test_memory_rate_limiter_blocks_over_limit() {
        let config = RateLimitConfig::per_minute(3);
        let limiter = MemoryRateLimiter::new(config);

        // Use up limit
        for _ in 0..3 {
            limiter.check("test").await.unwrap();
        }

        // 4th request should be denied
        let result = limiter.check("test").await.unwrap();
        assert!(!result.allowed);
        assert_eq!(result.remaining, 0);
        assert!(result.retry_after.is_some());
    }

    #[tokio::test]
    async fn test_memory_rate_limiter_reset() {
        let config = RateLimitConfig::per_minute(2);
        let limiter = MemoryRateLimiter::new(config);

        // Use up limit
        for _ in 0..2 {
            limiter.check("test").await.unwrap();
        }

        // Should be blocked
        let result = limiter.check("test").await.unwrap();
        assert!(!result.allowed);

        // Reset
        limiter.reset("test").await.unwrap();

        // Should be allowed again
        let result = limiter.check("test").await.unwrap();
        assert!(result.allowed);
    }

    #[tokio::test]
    async fn test_memory_rate_limiter_separate_keys() {
        let config = RateLimitConfig::per_minute(2);
        let limiter = MemoryRateLimiter::new(config);

        // Use up limit for key1
        for _ in 0..2 {
            limiter.check("key1").await.unwrap();
        }

        // key1 should be blocked
        let result = limiter.check("key1").await.unwrap();
        assert!(!result.allowed);

        // key2 should still be allowed
        let result = limiter.check("key2").await.unwrap();
        assert!(result.allowed);
    }

    #[tokio::test]
    async fn test_memory_rate_limiter_clear() {
        let config = RateLimitConfig::per_minute(2);
        let limiter = MemoryRateLimiter::new(config);

        limiter.check("key1").await.unwrap();
        limiter.check("key2").await.unwrap();

        assert_eq!(limiter.key_count(), 2);

        limiter.clear();

        assert_eq!(limiter.key_count(), 0);
    }

    /// Fix (2): info() must be a non-mutating peek — calling it must NOT consume quota.
    #[tokio::test]
    async fn test_memory_rate_limiter_info_non_destructive() {
        let config = RateLimitConfig::per_minute(10);
        let limiter = MemoryRateLimiter::new(config);

        // Consume 3 slots.
        for _ in 0..3 {
            limiter.check("test").await.unwrap();
        }

        // info() is a non-destructive peek: remaining = 10 - 3 = 7.
        let info = limiter.info("test").await.unwrap();
        assert_eq!(info.limit, 10);
        assert_eq!(info.remaining, 7, "info() must not consume a slot");

        // Calling info() again must not change remaining.
        let info2 = limiter.info("test").await.unwrap();
        assert_eq!(info2.remaining, 7, "info() must be idempotent");

        // A subsequent check() still sees only 3 consumed; it returns remaining=6
        // (10 - 3 consumed - 1 for this check).
        let result = limiter.check("test").await.unwrap();
        assert!(result.allowed, "quota was not consumed by info() calls");
        assert_eq!(result.remaining, 6);
    }
}
