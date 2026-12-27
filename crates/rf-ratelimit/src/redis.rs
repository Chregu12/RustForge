//! Redis-backed rate limiter for distributed deployments

use crate::{LimitInfo, LimitResult, RateLimitConfig, RateLimitError, RateLimiter};
use async_trait::async_trait;
use deadpool_redis::{Config, Pool, Runtime};
use redis::{Cmd, FromRedisValue};

/// Redis-backed rate limiter
///
/// Uses Redis sorted sets to implement sliding window rate limiting
/// across multiple servers.
///
/// # Example
///
/// ```no_run
/// use rf_ratelimit::{RedisRateLimiter, RateLimitConfig, RateLimiter};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let config = RateLimitConfig::per_minute(60);
/// let limiter = RedisRateLimiter::new("redis://localhost", config).await?;
///
/// let result = limiter.check("user:123").await?;
/// if result.allowed {
///     println!("Request allowed");
/// }
/// # Ok(())
/// # }
/// ```
pub struct RedisRateLimiter {
    connection: RedisConnection,
    config: RateLimitConfig,
    window_ms: i64,
}

enum RedisConnection {
    Standalone(Pool),
    #[cfg(feature = "redis-cluster")]
    Cluster(rf_tls::redis::ClusterConnection),
}

impl RedisConnection {
    async fn query<T: FromRedisValue>(&self, command: &Cmd) -> Result<T, RateLimitError> {
        match self {
            Self::Standalone(pool) => {
                let mut connection = pool.get().await.map_err(backend_error)?;
                command
                    .query_async(&mut connection)
                    .await
                    .map_err(backend_error)
            }
            #[cfg(feature = "redis-cluster")]
            Self::Cluster(connection) => command
                .query_async(&mut connection.clone())
                .await
                .map_err(backend_error),
        }
    }
}

fn backend_error(_: impl std::fmt::Display) -> RateLimitError {
    RateLimitError::BackendError("Redis rate limit operation failed".into())
}

impl RedisRateLimiter {
    /// Create new Redis rate limiter
    ///
    /// # Arguments
    ///
    /// * `redis_url` - Redis connection URL (e.g., "redis://localhost:6379")
    /// * `config` - Rate limit configuration
    pub async fn new(redis_url: &str, config: RateLimitConfig) -> Result<Self, RateLimitError> {
        let window_ms = Self::validate(&config)?;
        let info = rf_tls::redis::connection_info(redis_url).map_err(backend_error)?;
        let cfg = Config::from_connection_info(info);
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(|e| RateLimitError::BackendError(e.to_string()))?;

        // Test connection
        let mut conn = pool
            .get()
            .await
            .map_err(|e| RateLimitError::BackendError(e.to_string()))?;

        redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .map_err(|e| RateLimitError::BackendError(e.to_string()))?;

        Ok(Self {
            connection: RedisConnection::Standalone(pool),
            config,
            window_ms,
        })
    }

    /// Connect to Redis Cluster. Rate-limit updates use the primary for the
    /// requested key's slot. Include seeds from distinct primary nodes.
    #[cfg(feature = "redis-cluster")]
    pub async fn connect_cluster(
        seeds: &[&str],
        config: RateLimitConfig,
    ) -> Result<Self, RateLimitError> {
        use redis::ConnectionAddr;
        use std::time::Duration;

        let window_ms = Self::validate(&config)?;
        let nodes = seeds
            .iter()
            .map(|seed| rf_tls::redis::connection_info(seed))
            .collect::<redis::RedisResult<Vec<_>>>()
            .map_err(|_| RateLimitError::InvalidConfig("Invalid Redis Cluster seed".into()))?;
        let use_tls = nodes
            .first()
            .is_some_and(|node| matches!(node.addr, ConnectionAddr::TcpTls { .. }));
        if nodes.is_empty()
            || nodes.iter().any(|node| {
                node.redis.db != 0 || matches!(node.addr, ConnectionAddr::TcpTls { .. }) != use_tls
            })
        {
            return Err(RateLimitError::InvalidConfig(
                "Redis Cluster requires a common transport and database zero".into(),
            ));
        }
        let client = redis::cluster::ClusterClient::builder(nodes)
            .connection_timeout(Duration::from_secs(2))
            .response_timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| {
                RateLimitError::InvalidConfig("Invalid Redis Cluster configuration".into())
            })?;
        let connection = client
            .get_async_generic_connection::<rf_tls::redis::ClusterNode>()
            .await
            .map_err(backend_error)?;
        Ok(Self {
            connection: RedisConnection::Cluster(connection),
            config,
            window_ms,
        })
    }

    fn validate(config: &RateLimitConfig) -> Result<i64, RateLimitError> {
        let window_ms = i64::try_from(config.window.as_nanos().div_ceil(1_000_000))
            .ok()
            .filter(|ms| *ms > 0)
            .and_then(chrono::Duration::try_milliseconds)
            .and_then(|window| {
                chrono::Utc::now()
                    .checked_add_signed(window)
                    .map(|_| window.num_milliseconds())
            })
            .ok_or_else(|| RateLimitError::InvalidConfig("invalid Redis time window".into()))?;
        if config.max_requests > (1_u64 << 53) - 1 {
            return Err(RateLimitError::InvalidConfig(
                "request limit exceeds Redis Lua integer precision".into(),
            ));
        }
        Ok(window_ms)
    }

    /// Get Redis key for rate limit
    fn get_key(&self, key: &str) -> String {
        format!("{}:{}", self.config.key_prefix, key)
    }

    // Redis executes the complete check and increment without interleaving
    // another client. Server time avoids clock drift across app replicas.
    async fn inspect(&self, key: &str, consume: bool) -> Result<LimitResult, RateLimitError> {
        const WINDOW: &str = r#"
            local t = redis.call('TIME')
            local now = t[1] * 1000 + math.floor(t[2] / 1000)
            local window = tonumber(ARGV[1])
            local limit = tonumber(ARGV[2])
            redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', now - window)
            local count = redis.call('ZCARD', KEYS[1])
            local allowed = count < limit
            if allowed and ARGV[3] == '1' then
                -- Include the microsecond time and count so simultaneous calls
                -- never collapse into one member with a millisecond timestamp.
                local member = t[1] .. ':' .. t[2] .. ':' .. count
                redis.call('ZADD', KEYS[1], now, member)
                redis.call('PEXPIRE', KEYS[1], window)
                count = count + 1
            end
            local first = redis.call('ZRANGE', KEYS[1], 0, 0, 'WITHSCORES')
            local reset = (tonumber(first[2]) or now) + window
            return {allowed and 1 or 0, math.max(0, limit - count), reset, math.max(1, reset - now)}
        "#;
        let mut command = redis::cmd("EVAL");
        command
            .arg(WINDOW)
            .arg(1)
            .arg(self.get_key(key))
            .arg(self.window_ms)
            .arg(self.config.max_requests)
            .arg(u8::from(consume));
        let (allowed, remaining, reset_ms, wait_ms): (bool, u64, i64, u64) =
            self.connection.query(&command).await?;
        let reset_after = wait_ms.div_ceil(1000);
        let reset_at = chrono::DateTime::from_timestamp_millis(reset_ms)
            .ok_or_else(|| RateLimitError::BackendError("invalid Redis reset time".into()))?;
        Ok(LimitResult {
            allowed,
            limit: self.config.max_requests,
            remaining,
            reset_at,
            reset_after,
            retry_after: (!allowed).then_some(reset_after),
        })
    }
}

#[async_trait]
impl RateLimiter for RedisRateLimiter {
    async fn check(&self, key: &str) -> Result<LimitResult, RateLimitError> {
        self.inspect(key, true).await
    }

    async fn reset(&self, key: &str) -> Result<(), RateLimitError> {
        let _: () = self
            .connection
            .query(redis::cmd("DEL").arg(self.get_key(key)))
            .await?;

        tracing::debug!(key = %key, "Rate limit reset (Redis)");

        Ok(())
    }

    async fn info(&self, key: &str) -> Result<LimitInfo, RateLimitError> {
        let state = self.inspect(key, false).await?;
        Ok(LimitInfo {
            limit: state.limit,
            remaining: state.remaining,
            reset_at: state.reset_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    async fn limiter(config: RateLimitConfig) -> RedisRateLimiter {
        let url = std::env::var("RF_RATELIMIT_TEST_REDIS_URL")
            .expect("set RF_RATELIMIT_TEST_REDIS_URL to an isolated Redis instance");
        let prefix = format!("rf-limit-test-{}-{}", std::process::id(), config.key_prefix);
        RedisRateLimiter::new(&url, config.with_prefix(prefix))
            .await
            .unwrap()
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_rate_limiter() {
        let config = RateLimitConfig {
            max_requests: 5,
            window: Duration::from_secs(60),
            key_prefix: "test".to_string(),
        };

        let limiter = limiter(config).await;

        // Reset to ensure clean state
        limiter.reset("test:user").await.unwrap();

        // Should allow first 5 requests
        for i in 0..5 {
            let result = limiter.check("test:user").await.unwrap();
            assert!(result.allowed, "Request {} should be allowed", i + 1);
            assert_eq!(result.limit, 5);
            assert_eq!(result.remaining, 4 - i);
        }

        // 6th request should be blocked
        let result = limiter.check("test:user").await.unwrap();
        assert!(!result.allowed, "6th request should be blocked");
        assert_eq!(result.remaining, 0);
        assert!(result.retry_after.is_some());
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_reset() {
        let config = RateLimitConfig::per_minute(3);
        let limiter = limiter(config).await;

        limiter.reset("test:reset").await.unwrap();

        // Use up limit
        for _ in 0..3 {
            limiter.check("test:reset").await.unwrap();
        }

        // Should be blocked
        let result = limiter.check("test:reset").await.unwrap();
        assert!(!result.allowed);

        // Reset
        limiter.reset("test:reset").await.unwrap();

        // Should be allowed again
        let result = limiter.check("test:reset").await.unwrap();
        assert!(result.allowed);
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_info() {
        let config = RateLimitConfig::per_minute(10);
        let limiter = limiter(config).await;

        limiter.reset("test:info").await.unwrap();

        // Make 3 requests
        for _ in 0..3 {
            limiter.check("test:info").await.unwrap();
        }

        // Check info without incrementing
        let info = limiter.info("test:info").await.unwrap();
        assert_eq!(info.limit, 10);
        assert_eq!(info.remaining, 7);

        // Info should not have incremented
        let info2 = limiter.info("test:info").await.unwrap();
        assert_eq!(info2.remaining, 7);
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_separate_keys() {
        let config = RateLimitConfig::per_minute(2);
        let limiter = limiter(config).await;

        limiter.reset("user:1").await.unwrap();
        limiter.reset("user:2").await.unwrap();

        // Use up limit for user:1
        limiter.check("user:1").await.unwrap();
        limiter.check("user:1").await.unwrap();

        // user:1 should be blocked
        let result = limiter.check("user:1").await.unwrap();
        assert!(!result.allowed);

        // user:2 should still be allowed
        let result = limiter.check("user:2").await.unwrap();
        assert!(result.allowed);
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_concurrent_clients_enforce_one_shared_limit() {
        let mut clients = Vec::new();
        for _ in 0..4 {
            clients.push(std::sync::Arc::new(
                limiter(RateLimitConfig::per_minute(7)).await,
            ));
        }
        clients[0].reset("burst").await.unwrap();
        let mut calls = Vec::new();
        for i in 0..64 {
            let client = clients[i % clients.len()].clone();
            calls.push(tokio::spawn(
                async move { client.check("burst").await.unwrap() },
            ));
        }
        let mut allowed = Vec::new();
        for call in calls {
            let result = call.await.unwrap();
            if result.allowed {
                allowed.push(result.remaining);
            } else {
                assert!(result
                    .retry_after
                    .is_some_and(|secs| secs > 0 && secs <= 60));
            }
        }
        allowed.sort_unstable();
        assert_eq!(allowed, (0..7).collect::<Vec<_>>());
        assert_eq!(clients[0].info("burst").await.unwrap().remaining, 0);
        clients[0].reset("burst").await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_RATELIMIT_TEST_REDIS_URL"]
    async fn test_redis_fractional_window() {
        let limiter = limiter(RateLimitConfig::custom(1, Duration::from_millis(200))).await;
        limiter.reset("fraction").await.unwrap();
        assert!(limiter.check("fraction").await.unwrap().allowed);
        let denied = limiter.check("fraction").await.unwrap();
        assert!(!denied.allowed);
        assert_eq!(denied.retry_after, Some(1));
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(limiter.check("fraction").await.unwrap().allowed);
        limiter.reset("fraction").await.unwrap();
    }

    #[tokio::test]
    async fn test_redis_invalid_window_rejected_before_io() {
        for window in [Duration::ZERO, Duration::MAX] {
            assert!(matches!(
                RedisRateLimiter::new("redis://localhost", RateLimitConfig::custom(10, window))
                    .await,
                Err(RateLimitError::InvalidConfig(_))
            ));
        }
    }
}
