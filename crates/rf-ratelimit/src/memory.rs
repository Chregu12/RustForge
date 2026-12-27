//! Sliding-window rate limiting for a single application process.

use crate::{LimitInfo, LimitResult, RateLimitConfig, RateLimitError, RateLimiter};
use async_trait::async_trait;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::time::Instant;

#[derive(Default)]
struct State {
    buckets: HashMap<String, VecDeque<Instant>>,
    last_cleanup: Option<Instant>,
}

/// In-memory rate limiter. Clones share their quota in one process.
/// Use the Redis driver to share a quota across replicas.
#[derive(Clone)]
pub struct MemoryRateLimiter {
    state: Arc<Mutex<State>>,
    config: RateLimitConfig,
}

impl MemoryRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            config,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Clear the entire local quota.
    pub fn clear(&self) {
        *self.state() = State::default();
    }

    /// Number of clients tracked since the most recent expired-key sweep.
    pub fn key_count(&self) -> usize {
        self.state().buckets.len()
    }

    fn inspect(&self, key: &str, consume: bool) -> Result<LimitResult, RateLimitError> {
        let window = self.config.window;
        let wall_clock = jiff::Timestamp::now();
        let invalid_window = || RateLimitError::InvalidConfig("invalid rate limit window".into());
        let duration = jiff::SignedDuration::try_from(window).map_err(|_| invalid_window())?;
        if window.is_zero() || wall_clock.checked_add(duration).is_err() {
            return Err(invalid_window());
        }

        // Sample the monotonic clock inside the lock so insertions stay ordered.
        let mut state = self.state();
        let now = Instant::now();
        let sweep_interval = window.clamp(Duration::from_secs(1), Duration::from_secs(60));
        if state
            .last_cleanup
            .is_none_or(|last| now.duration_since(last) >= sweep_interval)
        {
            state.buckets.retain(|_, stamps| {
                stamps
                    .back()
                    .is_some_and(|&last| now.duration_since(last) < window)
            });
            state.last_cleanup = Some(now);
        }

        let mut count = 0;
        let mut oldest = None;
        if let Some(stamps) = state.buckets.get_mut(key) {
            while stamps
                .front()
                .is_some_and(|&first| now.duration_since(first) >= window)
            {
                stamps.pop_front();
            }
            count = stamps.len() as u64;
            oldest = stamps.front().copied();
            if stamps.is_empty() {
                state.buckets.remove(key);
            }
        }
        let allowed = count < self.config.max_requests;
        if consume && allowed {
            if let Some(stamps) = state.buckets.get_mut(key) {
                stamps.push_back(now);
            } else {
                state.buckets.insert(key.to_owned(), VecDeque::from([now]));
            }
            count += 1;
        }
        drop(state);

        let wait = oldest.map_or(window, |first| {
            window.saturating_sub(now.duration_since(first))
        });
        let reset_after = wait.as_secs() + u64::from(wait.subsec_nanos() != 0);
        let reset_at = wall_clock
            .checked_add(jiff::SignedDuration::try_from(wait).map_err(|_| invalid_window())?)
            .map_err(|_| invalid_window())?;
        Ok(LimitResult {
            allowed,
            limit: self.config.max_requests,
            remaining: self.config.max_requests.saturating_sub(count),
            reset_after,
            reset_at,
            retry_after: (!allowed).then_some(reset_after),
        })
    }
}

#[async_trait]
impl RateLimiter for MemoryRateLimiter {
    async fn check(&self, key: &str) -> Result<LimitResult, RateLimitError> {
        self.inspect(key, true)
    }

    async fn reset(&self, key: &str) -> Result<(), RateLimitError> {
        self.state().buckets.remove(key);
        Ok(())
    }

    /// Inspect an existing quota without recording a request or creating a bucket.
    async fn info(&self, key: &str) -> Result<LimitInfo, RateLimitError> {
        let result = self.inspect(key, false)?;
        Ok(LimitInfo {
            limit: result.limit,
            remaining: result.remaining,
            reset_at: result.reset_at,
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

    #[tokio::test(start_paused = true)]
    async fn retry_after_tracks_the_oldest_request_and_idle_keys_are_pruned() {
        let limiter =
            MemoryRateLimiter::new(RateLimitConfig::custom(2, Duration::from_millis(1500)));
        limiter.info("not-yet-a-client").await.unwrap();
        assert_eq!(limiter.key_count(), 0);
        for id in 0..100 {
            limiter.check(&id.to_string()).await.unwrap();
        }
        limiter.check("active").await.unwrap();
        tokio::time::advance(Duration::from_millis(800)).await;
        let second = limiter.check("active").await.unwrap();
        assert!(second.allowed);
        assert_eq!(second.reset_after, 1);
        assert_eq!(limiter.check("active").await.unwrap().retry_after, Some(1));
        tokio::time::advance(Duration::from_millis(700)).await;
        assert!(limiter.check("active").await.unwrap().allowed);
        assert_eq!(limiter.key_count(), 1);
        assert_eq!(limiter.info("active").await.unwrap().remaining, 0);
        tokio::time::advance(Duration::from_millis(800)).await;
        assert_eq!(limiter.info("active").await.unwrap().remaining, 1);
    }

    #[tokio::test]
    async fn invalid_windows_are_errors_and_never_panic_or_consume_quota() {
        for window in [
            Duration::ZERO,
            Duration::MAX,
            Duration::from_secs(u64::from(u32::MAX) * 10_000),
        ] {
            let limiter = MemoryRateLimiter::new(RateLimitConfig::custom(1, window));
            assert!(limiter.check("request").await.is_err());
            assert!(limiter.info("request").await.is_err());
            assert_eq!(limiter.key_count(), 0);
        }
    }
}
