//! Redis cache backend for production
//!
//! Provides a production-ready cache implementation using Redis as the backend.
//! Supports distributed caching, tag-based invalidation, and stampede prevention.
//!
//! ## Features
//!
//! - **Distributed**: Cache shared across multiple instances
//! - **Persistent**: Optional persistence with Redis
//! - **Tag Support**: Group related cache entries
//! - **Stampede Prevention**: Built-in locking mechanism
//! - **TTL Support**: Automatic expiration
//! - **Connection Pooling**: Efficient connection management
//!
//! ## Example
//!
//! ```no_run
//! use rf_cache::{RedisCache, Cache};
//! use std::time::Duration;
//!
//! # async fn example() -> Result<(), rf_cache::CacheError> {
//! let cache = RedisCache::new("redis://localhost:6379", "myapp").await?;
//!
//! // Basic operations
//! cache.set("key", &"value", Duration::from_secs(60)).await?;
//! let value: Option<String> = cache.get("key").await?;
//! cache.delete("key").await?;
//!
//! // With tags
//! cache.tags(&["users", "user:123"])
//!     .set("user:123:profile", &"data", Duration::from_secs(3600))
//!     .await?;
//!
//! // Invalidate by tag
//! cache.tags(&["users"]).flush().await?;
//! # Ok(())
//! # }
//! ```

use crate::redis_transport::RedisTransport;
#[cfg(feature = "redis-backend")]
use crate::{Cache, CacheError, CacheResult};
#[cfg(feature = "redis-backend")]
use async_trait::async_trait;
#[cfg(feature = "redis-backend")]
use deadpool_redis::{Config, Runtime};
#[cfg(any(test, feature = "redis-cluster"))]
use redis::ConnectionAddr;
#[cfg(feature = "redis-backend")]
use redis::{AsyncCommands, ConnectionInfo};
#[cfg(feature = "redis-backend")]
use serde::{de::DeserializeOwned, Serialize};
#[cfg(feature = "redis-backend")]
use std::time::Duration;

// Apply the same validation to pooled connections and subscription sockets.
// Never include the URL in diagnostics because it can contain credentials.
pub(crate) fn connection_info(url: &str) -> CacheResult<ConnectionInfo> {
    rf_tls::redis::connection_info(url)
        .map_err(|_| CacheError::Backend("Invalid Redis URL or pure ML-KEM TLS policy".into()))
}

const LEASE_MILLIS: i64 = 10_000;

fn redis_error(error: impl std::fmt::Display) -> CacheError {
    CacheError::Backend(error.to_string())
}

fn decode<T: DeserializeOwned>(data: Option<Vec<u8>>) -> CacheResult<Option<T>> {
    data.map(|bytes| {
        serde_json::from_slice(&bytes).map_err(|e| CacheError::Deserialization(e.to_string()))
    })
    .transpose()
}

fn ttl_ms(ttl: Duration) -> CacheResult<i64> {
    i64::try_from(ttl.as_nanos().div_ceil(1_000_000))
        .map_err(|_| CacheError::Backend("Redis TTL out of range".into()))
}

// Every lease has an independent owner token. A slow or cancelled task must
// neither release its successor's lease nor overwrite its computed value.
struct RedisLease {
    pool: RedisTransport,
    key: String,
    token: String,
    finished: bool,
}

impl RedisLease {
    async fn acquire(pool: &RedisTransport, key: &str) -> CacheResult<Option<Self>> {
        let token = format!("{:032x}", rand::random::<u128>());
        let mut conn = pool.get().await.map_err(redis_error)?;
        let acquired: Option<String> = redis::cmd("SET")
            .arg(key)
            .arg(&token)
            .arg("NX")
            .arg("PX")
            .arg(LEASE_MILLIS)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(acquired.map(|_| Self {
            pool: pool.clone(),
            key: key.into(),
            token,
            finished: false,
        }))
    }

    async fn renew(&self) -> CacheResult<()> {
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        let renewed: bool = redis::cmd("EVAL")
            .arg(
                "if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
                  return redis.call('PEXPIRE', KEYS[1], ARGV[2])",
            )
            .arg(1)
            .arg(&self.key)
            .arg(&self.token)
            .arg(LEASE_MILLIS)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        renewed.then_some(()).ok_or_else(Self::lost)
    }

    fn lost() -> CacheError {
        CacheError::Backend("Lost ownership of Redis cache lock".into())
    }

    async fn publish<T: Serialize>(
        &mut self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        let bytes =
            serde_json::to_vec(value).map_err(|e| CacheError::Serialization(e.to_string()))?;
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        let published: bool = redis::cmd("EVAL")
            .arg(
                "if redis.call('GET', KEYS[1]) ~= ARGV[1] then return 0 end
                  if tonumber(ARGV[3]) > 0 then
                    redis.call('SET', KEYS[2], ARGV[2], 'PX', ARGV[3])
                  end
                  redis.call('DEL', KEYS[1])
                  return 1",
            )
            .arg(2)
            .arg(&self.key)
            .arg(key)
            .arg(&self.token)
            .arg(bytes)
            .arg(ttl_ms(ttl)?)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        self.finished = true;
        published.then_some(()).ok_or_else(Self::lost)
    }

    async fn release_token(pool: &RedisTransport, key: &str, token: &str) -> CacheResult<()> {
        let mut conn = pool.get().await.map_err(redis_error)?;
        redis::cmd("EVAL")
            .arg(
                "if redis.call('GET', KEYS[1]) == ARGV[1] then
                      return redis.call('DEL', KEYS[1])
                  end
                  return 0",
            )
            .arg(1)
            .arg(key)
            .arg(token)
            .query_async::<i64>(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(())
    }

    async fn release(&mut self) -> CacheResult<()> {
        Self::release_token(&self.pool, &self.key, &self.token).await?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for RedisLease {
    fn drop(&mut self) {
        // Async cancellation can interrupt either the callback or Redis I/O.
        // The finite lease also covers a process crash or a stopped runtime.
        if !self.finished {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let (pool, key, token) = (self.pool.clone(), self.key.clone(), self.token.clone());
                handle.spawn(async move {
                    let _ = Self::release_token(&pool, &key, &token).await;
                });
            }
        }
    }
}

#[cfg(feature = "redis-backend")]
/// Redis cache backend
///
/// Provides a production-ready cache implementation using Redis.
/// Supports distributed caching, tagging, and advanced features.
#[derive(Clone)]
pub struct RedisCache {
    pool: RedisTransport,
    prefix: String,
}

#[cfg(feature = "redis-backend")]
impl RedisCache {
    /// Create new Redis cache
    ///
    /// # Arguments
    ///
    /// * `redis_url` - Redis connection URL (e.g., "redis://localhost:6379")
    /// * `prefix` - Cache key prefix for namespacing
    ///
    /// # Example
    ///
    /// ```no_run
    /// # use rf_cache::RedisCache;
    /// # async fn example() -> Result<(), rf_cache::CacheError> {
    /// let cache = RedisCache::new("redis://localhost:6379", "myapp").await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn new(redis_url: &str, prefix: &str) -> CacheResult<Self> {
        let cache = Self::connect_lazy(redis_url, prefix)?;
        let mut conn = cache.pool.get().await.map_err(redis_error)?;
        redis::cmd("PING")
            .query_async::<String>(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(cache)
    }

    /// Configure the pool without requiring Redis to be online at startup.
    /// The first operation establishes the connection.
    pub fn connect_lazy(redis_url: &str, prefix: &str) -> CacheResult<Self> {
        let cfg = Config::from_connection_info(connection_info(redis_url)?);
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(redis_error)?;
        Ok(Self {
            pool: RedisTransport::Standalone(pool),
            prefix: prefix.to_owned(),
        })
    }

    /// Connect to a Redis Cluster using seeds with primary-only routing.
    /// The namespace uses one hash slot to keep tags, leases and flushes
    /// together. Use separate application namespaces to spread distinct caches.
    #[cfg(feature = "redis-cluster")]
    pub async fn connect_cluster(seeds: &[&str], namespace: &str) -> CacheResult<Self> {
        use std::fmt::Write;

        if seeds.is_empty() || namespace.is_empty() {
            return Err(CacheError::Backend(
                "Cluster cache requires a namespace and at least one seed".into(),
            ));
        }
        let nodes = seeds
            .iter()
            .map(|seed| connection_info(seed))
            .collect::<CacheResult<Vec<_>>>()?;
        let use_tls = matches!(nodes[0].addr, ConnectionAddr::TcpTls { .. });
        if nodes.iter().any(|node| {
            node.redis.db != 0 || matches!(node.addr, ConnectionAddr::TcpTls { .. }) != use_tls
        }) {
            return Err(CacheError::Backend(
                "Redis Cluster requires one transport mode and database zero".into(),
            ));
        }
        let client = redis::cluster::ClusterClient::builder(nodes)
            .connection_timeout(Duration::from_secs(2))
            .response_timeout(Duration::from_secs(2))
            .build()
            .map_err(|_| CacheError::Backend("Invalid Redis Cluster configuration".into()))?;
        let connection = client
            .get_async_generic_connection::<rf_tls::redis::ClusterNode>()
            .await
            .map_err(|_| CacheError::Backend("Could not connect to Redis Cluster".into()))?;

        // Encode the namespace so user-provided braces cannot change the slot.
        let mut prefix = String::from("rf-cache:{");
        for byte in namespace.bytes() {
            write!(&mut prefix, "{byte:02x}").expect("writing to a string cannot fail");
        }
        prefix.push('}');
        Ok(Self {
            pool: RedisTransport::Cluster(connection),
            prefix,
        })
    }

    pub(crate) fn prefix(&self) -> &str {
        &self.prefix
    }

    pub(crate) async fn set_serialized(
        &self,
        key: &str,
        data: Vec<u8>,
        ttl: Duration,
    ) -> CacheResult<()> {
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        let key = self.cache_key(key);
        if ttl.is_zero() {
            conn.del::<_, ()>(&key).await.map_err(redis_error)?;
        } else {
            conn.pset_ex::<_, _, ()>(&key, data, ttl_ms(ttl)? as u64)
                .await
                .map_err(redis_error)?;
        }
        Ok(())
    }

    pub(crate) async fn add_serialized(
        &self,
        key: &str,
        data: Vec<u8>,
        ttl: Duration,
    ) -> CacheResult<bool> {
        if ttl.is_zero() {
            return Ok(false);
        }
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        let result: Option<String> = redis::cmd("SET")
            .arg(self.cache_key(key))
            .arg(data)
            .arg("NX")
            .arg("PX")
            .arg(ttl_ms(ttl)?)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)?;
        Ok(result.is_some())
    }

    pub(crate) async fn get_serialized(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let cache_key = self.cache_key(key);

        conn.get(&cache_key).await.map_err(redis_error)
    }

    pub(crate) async fn increment_serialized(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        redis::cmd("INCRBY")
            .arg(self.cache_key(key))
            .arg(amount)
            .query_async(&mut conn)
            .await
            .map_err(redis_error)
    }

    pub(crate) async fn pull<T: DeserializeOwned + Send>(
        &self,
        key: &str,
    ) -> CacheResult<Option<T>> {
        let mut conn = self.pool.get().await.map_err(redis_error)?;
        // Use an atomic script so Redis versions before GETDEL are also supported.
        let data: Option<Vec<u8>> = redis::Script::new(
            "local value = redis.call('GET', KEYS[1]); if value then redis.call('DEL', KEYS[1]); end; return value",
        )
        .key(self.cache_key(key))
        .invoke_async(&mut conn)
        .await
        .map_err(redis_error)?;
        decode(data)
    }

    /// Get cache key with prefix
    fn cache_key(&self, key: &str) -> String {
        format!("{}:cache:{}", self.prefix, key)
    }

    /// Get tag key
    fn tag_key(&self, tag: &str) -> String {
        format!("{}:tag:{}", self.prefix, tag)
    }

    /// Get lock key
    fn lock_key(&self, key: &str) -> String {
        format!("{}:lock:{}", self.prefix, key)
    }

    /// Create tagged cache
    pub fn tags(&self, tags: &[&str]) -> RedisTaggedCache {
        RedisTaggedCache {
            cache: self.clone(),
            tags: tags.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Remember with lock (stampede prevention)
    ///
    /// Prevents cache stampede by using distributed locks.
    /// Only one process will compute the value while others wait.
    pub async fn remember_with_lock<T, F, Fut>(
        &self,
        key: &str,
        ttl: Duration,
        f: F,
    ) -> CacheResult<T>
    where
        T: Serialize + DeserializeOwned + Send + Sync + 'static,
        F: FnOnce() -> Fut + Send,
        Fut: std::future::Future<Output = CacheResult<T>> + Send,
    {
        let lock_key = self.lock_key(key);
        let mut delay = Duration::from_millis(10);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let mut lease = loop {
            if let Some(value) = self.get(key).await? {
                return Ok(value);
            }
            if let Some(lease) = RedisLease::acquire(&self.pool, &lock_key).await? {
                break lease;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(CacheError::Backend(
                    "Timed out waiting for Redis cache lock".into(),
                ));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_millis(125));
        };
        if let Some(value) = self.get(key).await? {
            lease.release().await?;
            return Ok(value);
        }

        let compute = f();
        tokio::pin!(compute);
        let value = loop {
            tokio::select! {
                result = &mut compute => match result {
                    Ok(value) => break value,
                    Err(error) => {
                        lease.release().await?;
                        return Err(error);
                    }
                },
                _ = tokio::time::sleep(Duration::from_secs(3)) => lease.renew().await?,
            }
        };
        lease.publish(&self.cache_key(key), &value, ttl).await?;
        Ok(value)
    }

    /// Add key to tag
    async fn add_tag(&self, tag: &str, key: &str) -> CacheResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let tag_key = self.tag_key(tag);
        let cache_key = self.cache_key(key);

        let _: () = conn
            .sadd(&tag_key, &cache_key)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(())
    }

    /// Flush tag
    async fn flush_tag(&self, tag: &str) -> CacheResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let tag_key = self.tag_key(tag);

        // Get all keys with this tag
        let keys: Vec<String> = conn
            .smembers(&tag_key)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        // Delete all keys
        if !keys.is_empty() {
            let _: () = conn
                .del(&keys)
                .await
                .map_err(|e| CacheError::Backend(e.to_string()))?;
        }

        // Delete tag set
        let _: () = conn
            .del(&tag_key)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(())
    }
}

#[cfg(feature = "redis-backend")]
#[async_trait]
impl Cache for RedisCache {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        decode(self.get_serialized(key).await?)
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        let data =
            serde_json::to_vec(value).map_err(|e| CacheError::Serialization(e.to_string()))?;
        self.set_serialized(key, data, ttl).await
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let cache_key = self.cache_key(key);

        let _: () = conn
            .del(&cache_key)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(())
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let cache_key = self.cache_key(key);

        let exists: bool = conn
            .exists(&cache_key)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(exists)
    }

    async fn increment(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let mut conn = self.pool.get().await?;
        // Preserve the existing TTL and apply the Cache trait's one-day
        // default only to a newly created counter. Return the decimal
        // value as a string so Lua's numbers never round a large i64.
        redis::Script::new(
            "local existed = redis.call('EXISTS', KEYS[1]);              redis.call('INCRBY', KEYS[1], ARGV[1]);              if existed == 0 then redis.call('PEXPIRE', KEYS[1], 86400000) end;              return redis.call('GET', KEYS[1]);"
        )
        .key(self.cache_key(key)).arg(amount).invoke_async(&mut conn).await.map_err(redis_error)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        let cache_key = self.cache_key(key);

        // PEXPIRE returns 1 if the timeout was set, 0 if the key does not exist.
        let updated: i64 = redis::cmd("PEXPIRE")
            .arg(&cache_key)
            .arg(ttl_ms(ttl)?)
            .query_async(&mut conn)
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        Ok(updated == 1)
    }

    async fn flush(&self) -> CacheResult<()> {
        let mut conn = self
            .pool
            .get()
            .await
            .map_err(|e| CacheError::Backend(e.to_string()))?;

        // Escape Redis glob syntax so a literal prefix cannot flush other tenants.
        let mut pattern = String::new();
        for ch in self.prefix.chars() {
            if matches!(ch, '*' | '?' | '[' | ']' | '\\') {
                pattern.push('\\');
            }
            pattern.push(ch);
        }
        pattern.push_str(":*");
        let mut cursor = 0_u64;
        loop {
            let (next, keys) = conn
                .scan(cursor, &pattern, &self.prefix)
                .await
                .map_err(redis_error)?;
            if !keys.is_empty() {
                conn.del::<_, ()>(&keys).await.map_err(redis_error)?;
            }
            cursor = next;
            if cursor == 0 {
                break;
            }
        }

        Ok(())
    }
}

#[cfg(feature = "redis-backend")]
/// Tagged cache for Redis
pub struct RedisTaggedCache {
    cache: RedisCache,
    tags: Vec<String>,
}

#[cfg(feature = "redis-backend")]
impl RedisTaggedCache {
    /// Set value with tags
    pub async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        self.cache.set(key, value, ttl).await?;

        // Add tags
        for tag in &self.tags {
            self.cache.add_tag(tag, key).await?;
        }

        Ok(())
    }

    /// Get value
    pub async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        self.cache.get(key).await
    }

    /// Flush all entries with these tags
    pub async fn flush(&self) -> CacheResult<()> {
        for tag in &self.tags {
            self.cache.flush_tag(tag).await?;
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "redis-backend"))]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn redis_transport_rejects_insecure_urls_and_redacts_credentials() {
        let url = "rediss://user:secretvalue@localhost:6379/4#insecure";
        let error = connection_info(url).unwrap_err().to_string();
        assert!(!error.contains("secretvalue"));
        assert!(connection_info("redis://localhost:6379/4").is_ok());
        let invalid = connection_info("bad://user:secretvalue@localhost")
            .unwrap_err()
            .to_string();
        assert!(!invalid.contains("secretvalue"));
    }

    #[test]
    fn redis_tls_connects_with_verification_and_selected_database() {
        let info = connection_info("rediss://example.test:6380/4").unwrap();
        assert!(matches!(
            info.addr,
            ConnectionAddr::TcpTls {
                insecure: false,
                port: 6380,
                ..
            }
        ));
        assert_eq!(info.redis.db, 4);
    }

    async fn connect(prefix: &str) -> RedisCache {
        let url = std::env::var("RF_CACHE_TEST_REDIS_URL")
            .expect("set RF_CACHE_TEST_REDIS_URL to an isolated Redis instance");
        RedisCache::new(&url, prefix).await.unwrap()
    }

    async fn create_test_cache() -> RedisCache {
        connect(&format!("rf-cache-test-{:032x}", rand::random::<u128>())).await
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_basic_operations() {
        let cache = create_test_cache().await;
        cache.flush().await.unwrap();

        // Set and get
        cache
            .set("key1", &"value1", Duration::from_secs(60))
            .await
            .unwrap();
        let value: Option<String> = cache.get("key1").await.unwrap();
        assert_eq!(value, Some("value1".to_string()));

        // Delete
        cache.delete("key1").await.unwrap();
        let value: Option<String> = cache.get("key1").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_distributed_cache() {
        let cache1 = create_test_cache().await;
        let cache2 = connect(&cache1.prefix).await;

        cache1.flush().await.unwrap();

        // Set in cache1
        cache1
            .set("shared", &"value", Duration::from_secs(60))
            .await
            .unwrap();

        // Get from cache2 (different instance)
        let value: Option<String> = cache2.get("shared").await.unwrap();
        assert_eq!(value, Some("value".to_string()));
        cache1.flush().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_ttl_expiration() {
        let cache = create_test_cache().await;
        cache.flush().await.unwrap();

        cache
            .set("key", &"value", Duration::from_secs(1))
            .await
            .unwrap();

        let value: Option<String> = cache.get("key").await.unwrap();
        assert_eq!(value, Some("value".to_string()));

        tokio::time::sleep(Duration::from_secs(2)).await;

        let value: Option<String> = cache.get("key").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_tags() {
        let cache = create_test_cache().await;
        cache.flush().await.unwrap();

        cache
            .tags(&["users", "user:1"])
            .set("user:1:profile", &"data1", Duration::from_secs(60))
            .await
            .unwrap();

        cache
            .tags(&["users", "user:2"])
            .set("user:2:profile", &"data2", Duration::from_secs(60))
            .await
            .unwrap();

        // Flush by tag
        cache.tags(&["users"]).flush().await.unwrap();

        let value: Option<String> = cache.get("user:1:profile").await.unwrap();
        assert_eq!(value, None);

        let value: Option<String> = cache.get("user:2:profile").await.unwrap();
        assert_eq!(value, None);
        cache.flush().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_remember_with_lock() {
        let cache = create_test_cache().await;
        cache.flush().await.unwrap();

        let value: String = cache
            .remember_with_lock("expensive", Duration::from_secs(60), || async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok("computed".to_string())
            })
            .await
            .unwrap();

        assert_eq!(value, "computed");

        // Second call should use cached value (no delay)
        let value: String = cache
            .remember_with_lock("expensive", Duration::from_secs(60), || async {
                panic!("cache hit must not recompute the value")
            })
            .await
            .unwrap();

        assert_eq!(value, "computed");
        cache.flush().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_concurrent_stampede_prevention() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let cache = create_test_cache().await;
        let counter = Arc::new(AtomicUsize::new(0));
        let mut handles = vec![];
        for _ in 0..8 {
            let instance = connect(&cache.prefix).await;
            let counter = counter.clone();
            handles.push(tokio::spawn(async move {
                instance
                    .remember_with_lock("expensive", Duration::from_secs(60), || async {
                        counter.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        Ok("computed".to_string())
                    })
                    .await
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap().unwrap(), "computed");
        }
        assert_eq!(counter.load(Ordering::SeqCst), 1);
        cache.flush().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
    async fn test_redis_lock_ownership_and_recovery() {
        let cache = create_test_cache().await;
        let lock_key = cache.lock_key("counter");
        let key = cache.cache_key("counter");
        let mut stale = RedisLease::acquire(&cache.pool, &lock_key)
            .await
            .unwrap()
            .unwrap();
        let mut conn = cache.pool.get().await.unwrap();
        conn.del::<_, ()>(&lock_key).await.unwrap();
        let mut current = RedisLease::acquire(&cache.pool, &lock_key)
            .await
            .unwrap()
            .unwrap();
        let ttl = Duration::from_secs(60);
        assert!(stale.renew().await.is_err());
        assert!(stale.publish(&key, &123, ttl).await.is_err());
        stale.release().await.unwrap();
        current.renew().await.unwrap();
        current.publish(&key, &456, ttl).await.unwrap();
        assert_eq!(cache.get::<u32>("counter").await.unwrap(), Some(456));

        let result: CacheResult<u32> = cache
            .remember_with_lock("failed", ttl, || async {
                Err(CacheError::Backend("expected error".into()))
            })
            .await;
        assert!(result.is_err());
        assert!(!conn
            .exists::<_, bool>(cache.lock_key("failed"))
            .await
            .unwrap());
        let (ready, waiting) = tokio::sync::oneshot::channel();
        let other = cache.clone();
        let task = tokio::spawn(async move {
            other
                .remember_with_lock("aborted", ttl, || async {
                    ready.send(()).unwrap();
                    std::future::pending::<CacheResult<u32>>().await
                })
                .await
        });
        waiting.await.unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let recovered = tokio::time::timeout(
            Duration::from_secs(3),
            cache.remember_with_lock("aborted", ttl, || async { Ok(42_u32) }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(recovered, 42);
        cache.flush().await.unwrap();
    }
}
