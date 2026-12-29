//! Queue configuration and backend selection
//!
//! Provides configuration structs and factory functions for creating queue backends.

use crate::error::{QueueError, QueueResult};
use crate::queue::Queue;
use crate::{MemoryQueue, NullQueue};
use std::sync::Arc;

#[cfg(feature = "redis-backend")]
use crate::RedisQueue;

/// Queue backend configuration
#[derive(Clone)]
pub enum QueueConfig {
    /// In-memory queue (for development/testing)
    Memory,

    /// Deliberately discard all dispatches to this connection.
    Null,

    /// Redis queue (for production)
    #[cfg(feature = "redis-backend")]
    Redis {
        /// Redis connection URL
        url: String,
        /// Queue prefix for namespacing
        prefix: String,
    },
}

impl std::fmt::Debug for QueueConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Memory => formatter.write_str("Memory"),
            Self::Null => formatter.write_str("Null"),
            #[cfg(feature = "redis-backend")]
            Self::Redis { prefix, .. } => formatter
                .debug_struct("Redis")
                .field("url", &"[redacted]")
                .field("prefix", prefix)
                .finish(),
        }
    }
}

impl QueueConfig {
    /// Create memory backend configuration
    pub fn memory() -> Self {
        Self::Memory
    }

    /// Explicitly select a backend that discards all dispatches.
    pub fn discard_jobs() -> Self {
        Self::Null
    }

    /// Create Redis backend configuration
    #[cfg(feature = "redis-backend")]
    pub fn redis(url: impl Into<String>, prefix: impl Into<String>) -> Self {
        Self::Redis {
            url: url.into(),
            prefix: prefix.into(),
        }
    }

    /// Create Redis backend from environment variables
    ///
    /// Looks for:
    /// - `REDIS_URL` or defaults to "redis://localhost:6379"
    /// - `QUEUE_PREFIX` or defaults to "queue"
    #[cfg(feature = "redis-backend")]
    pub fn redis_from_env() -> Self {
        let url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".to_string());
        let prefix = std::env::var("QUEUE_PREFIX").unwrap_or_else(|_| "queue".to_string());

        Self::Redis { url, prefix }
    }

    /// Create queue backend from configuration
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_queue::{QueueConfig, Queue};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // Memory backend
    /// let queue = QueueConfig::memory().build().await?;
    ///
    /// // Redis backend (requires redis-backend feature)
    /// #[cfg(feature = "redis-backend")]
    /// let queue = QueueConfig::redis("redis://localhost", "myapp").build().await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn build(self) -> QueueResult<Arc<dyn Queue>> {
        match self {
            Self::Memory => Ok(Arc::new(MemoryQueue::new())),
            Self::Null => Ok(Arc::new(NullQueue::discard_jobs())),

            #[cfg(feature = "redis-backend")]
            Self::Redis { url, prefix } => {
                let queue = RedisQueue::new(&url, &prefix).await?;
                Ok(Arc::new(queue))
            }
        }
    }
}

/// Queue configuration builder
///
/// Provides a fluent interface for building queue configurations.
///
/// # Example
///
/// ```no_run
/// use rf_queue::QueueConfigBuilder;
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let queue = QueueConfigBuilder::new()
///     .backend("redis")
///     .redis_url("redis://localhost:6379")
///     .prefix("myapp")
///     .build()
///     .await?;
/// # Ok(())
/// # }
/// ```
pub struct QueueConfigBuilder {
    backend: String,
    redis_url: Option<String>,
    prefix: Option<String>,
    allow_discard: bool,
}

impl QueueConfigBuilder {
    /// Create new builder
    pub fn new() -> Self {
        Self {
            backend: "memory".to_string(),
            redis_url: None,
            prefix: None,
            allow_discard: false,
        }
    }

    /// Set backend type ("memory", "redis" or "null")
    pub fn backend(mut self, backend: impl Into<String>) -> Self {
        self.backend = backend.into();
        self
    }

    /// Allow an explicit `null` backend selection to discard dispatches.
    pub fn allow_discarding_jobs(mut self) -> Self {
        self.allow_discard = true;
        self
    }

    /// Set Redis URL
    pub fn redis_url(mut self, url: impl Into<String>) -> Self {
        self.redis_url = Some(url.into());
        self
    }

    /// Set queue prefix
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Build queue from configuration
    pub async fn build(self) -> QueueResult<Arc<dyn Queue>> {
        let config = match self.backend.as_str() {
            "memory" => QueueConfig::Memory,
            "null" if self.allow_discard => QueueConfig::Null,
            "null" => {
                return Err(QueueError::ConfigError(
                    "The null backend requires allow_discarding_jobs()".into(),
                ))
            }

            #[cfg(feature = "redis-backend")]
            "redis" => {
                let url = self
                    .redis_url
                    .or_else(|| std::env::var("REDIS_URL").ok())
                    .unwrap_or_else(|| "redis://localhost:6379".to_string());

                let prefix = self
                    .prefix
                    .or_else(|| std::env::var("QUEUE_PREFIX").ok())
                    .unwrap_or_else(|| "queue".to_string());

                QueueConfig::Redis { url, prefix }
            }

            #[cfg(not(feature = "redis-backend"))]
            "redis" => {
                return Err(QueueError::ConfigError(
                    "Redis backend not enabled. Enable 'redis-backend' feature".to_string(),
                ))
            }

            _ => {
                return Err(QueueError::ConfigError(format!(
                    "Unknown backend: {}",
                    self.backend
                )))
            }
        };

        config.build().await
    }
}

impl Default for QueueConfigBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    #[tokio::test]
    async fn test_memory_config() {
        let queue = QueueConfig::memory().build().await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_builder_memory() {
        let queue = QueueConfigBuilder::new()
            .backend("memory")
            .build()
            .await
            .unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }

    #[tokio::test]
    #[cfg(feature = "redis-backend")]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_redis_config() {
        let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("Redis test service required");
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = QueueConfig::redis(url, prefix).build().await.unwrap();
        queue.clear("default").await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }

    #[tokio::test]
    #[cfg(feature = "redis-backend")]
    #[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
    async fn test_builder_redis() {
        let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("Redis test service required");
        let prefix = format!("rf-test-{}", uuid::Uuid::new_v4());
        let queue = QueueConfigBuilder::new()
            .backend("redis")
            .redis_url(url)
            .prefix(prefix)
            .build()
            .await
            .unwrap();
        queue.clear("default").await.unwrap();
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }
}
