//! Memcached cache backend driver
//!
//! Provides a distributed caching solution using Memcached servers.

use crate::{Cache, CacheError, CacheResult};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use std::time::Duration;

/// Memcached cache driver
pub struct MemcachedDriver {
    client: memcache::Client,
    prefix: String,
}

impl MemcachedDriver {
    /// Create a new Memcached driver
    ///
    /// # Arguments
    ///
    /// * `servers` - List of Memcached server URLs (e.g., "memcache://localhost:11211")
    /// * `prefix` - Key prefix for namespacing
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_cache::drivers::memcached::MemcachedDriver;
    ///
    /// let driver = MemcachedDriver::new(
    ///     vec!["memcache://localhost:11211".to_string()],
    ///     "myapp".to_string()
    /// ).unwrap();
    /// ```
    pub fn new(servers: Vec<String>, prefix: String) -> Result<Self, CacheError> {
        if servers.is_empty() {
            return Err(CacheError::Backend("Memcached requires a server".into()));
        }
        for server in &servers {
            Self::validate_local_url(server)?;
        }
        let client = memcache::Client::connect(servers)
            .map_err(|e| CacheError::Backend(format!("Failed to connect to Memcached: {}", e)))?;

        Ok(Self { client, prefix })
    }

    fn validate_local_url(server: &str) -> CacheResult<()> {
        let url = memcache::Url::parse(server)
            .map_err(|error| CacheError::Backend(format!("Invalid Memcached URL: {error}")))?;
        let tls_options = url.query_pairs().any(|(key, _)| {
            matches!(
                key.as_ref(),
                "verify_mode" | "ca_path" | "key_path" | "cert_path"
            )
        });
        if url.scheme() == "memcache+tls" || tls_options {
            return Err(CacheError::Backend(
                "Direct Memcached TLS cannot enforce pure ML-KEM. Configure an explicit local pure ML-KEM proxy endpoint.".into(),
            ));
        }

        let local = match url.scheme() {
            "memcache" | "memcache+tcp" | "memcache+udp" => {
                url.host_str().is_some_and(rf_tls::is_loopback_host)
                    || (cfg!(unix)
                        && url.scheme() == "memcache"
                        && url.host().is_none()
                        && url.path().len() > 1
                        && !url
                            .query_pairs()
                            .any(|(key, value)| key == "udp" && value == "true"))
            }
            "memcache+unix" => cfg!(unix) && url.host().is_none() && url.path().len() > 1,
            _ => false,
        };
        if !local {
            return Err(CacheError::Backend(
                "Memcached requires a loopback address or local Unix socket. For remote servers configure a local pure ML-KEM proxy.".into(),
            ));
        }
        Ok(())
    }

    /// Create a new Memcached driver with default prefix
    pub fn with_default_prefix(servers: Vec<String>) -> Result<Self, CacheError> {
        Self::new(servers, "rf_cache".to_string())
    }

    // Memcached interprets values over 30 days as absolute UNIX times and
    // zero as no expiry. Round up fractional seconds so a short TTL never
    // becomes a permanent entry.
    fn expiration(ttl: Duration) -> CacheResult<u32> {
        let secs = ttl
            .as_secs()
            .saturating_add(u64::from(ttl.subsec_nanos() > 0));
        let value = if secs > 30 * 24 * 3600 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| CacheError::Backend(e.to_string()))?
                .as_secs()
                .saturating_add(secs)
        } else {
            secs
        };
        u32::try_from(value).map_err(|_| CacheError::Backend("Memcached TTL out of range".into()))
    }

    /// Generate prefixed key
    fn make_key(&self, key: &str) -> String {
        format!("{}:{}", self.prefix, key)
    }
}

#[async_trait]
impl Cache for MemcachedDriver {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        let prefixed_key = self.make_key(key);

        // Memcached operations are synchronous, so we use tokio::task::spawn_blocking
        let client = self.client.clone();
        let result = tokio::task::spawn_blocking(move || client.get::<String>(&prefixed_key))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?;

        match result {
            Ok(Some(value)) => {
                let deserialized = serde_json::from_str(&value)
                    .map_err(|e| CacheError::Deserialization(e.to_string()))?;
                Ok(Some(deserialized))
            }
            Ok(None) => Ok(None),
            Err(e) => Err(CacheError::Backend(format!("Memcached get error: {e}"))),
        }
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        if ttl.is_zero() {
            return self.delete(key).await;
        }
        let prefixed_key = self.make_key(key);
        let serialized =
            serde_json::to_string(value).map_err(|e| CacheError::Serialization(e.to_string()))?;
        let expiration = Self::expiration(ttl)?;

        let client = self.client.clone();
        tokio::task::spawn_blocking(move || client.set(&prefixed_key, serialized, expiration))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
            .map_err(|e| CacheError::Backend(format!("Memcached set error: {}", e)))?;

        Ok(())
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        let prefixed_key = self.make_key(key);
        let client = self.client.clone();

        tokio::task::spawn_blocking(move || client.delete(&prefixed_key))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
            .map_err(|e| CacheError::Backend(format!("Memcached delete error: {}", e)))?;

        Ok(())
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        let prefixed_key = self.make_key(key);
        let client = self.client.clone();

        tokio::task::spawn_blocking(move || client.get::<Vec<u8>>(&prefixed_key))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {e}")))?
            .map(|value| value.is_some())
            .map_err(|e| CacheError::Backend(format!("Memcached exists error: {e}")))
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        MemcachedOps::touch(self, key, ttl).await
    }

    /// Memcached has no per-prefix flush command. Use only with a dedicated server.
    async fn flush(&self) -> CacheResult<()> {
        let client = self.client.clone();

        tokio::task::spawn_blocking(move || client.flush())
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
            .map_err(|e| CacheError::Backend(format!("Memcached flush error: {}", e)))?;

        Ok(())
    }
}

/// Extension trait for Memcached-specific operations
#[async_trait]
pub trait MemcachedOps: Cache {
    /// Increment a counter value
    async fn increment(&self, key: &str, amount: u64) -> CacheResult<u64>;

    /// Decrement a counter value
    async fn decrement(&self, key: &str, amount: u64) -> CacheResult<u64>;

    /// Touch a key to extend its TTL
    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool>;
}

#[async_trait]
impl MemcachedOps for MemcachedDriver {
    async fn increment(&self, key: &str, amount: u64) -> CacheResult<u64> {
        let prefixed_key = self.make_key(key);
        let client = self.client.clone();

        let result = tokio::task::spawn_blocking(move || client.increment(&prefixed_key, amount))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
            .map_err(|e| CacheError::Backend(format!("Memcached increment error: {}", e)))?;

        Ok(result)
    }

    async fn decrement(&self, key: &str, amount: u64) -> CacheResult<u64> {
        let prefixed_key = self.make_key(key);
        let client = self.client.clone();

        let result = tokio::task::spawn_blocking(move || client.decrement(&prefixed_key, amount))
            .await
            .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
            .map_err(|e| CacheError::Backend(format!("Memcached decrement error: {}", e)))?;

        Ok(result)
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        let prefixed_key = self.make_key(key);
        let expiration = Self::expiration(ttl)?;
        let client = self.client.clone();

        let result = tokio::task::spawn_blocking(move || {
            if ttl.is_zero() {
                client.delete(&prefixed_key)
            } else {
                client.touch(&prefixed_key, expiration)
            }
        })
        .await
        .map_err(|e| CacheError::Backend(format!("Task join error: {}", e)))?
        .map_err(|e| CacheError::Backend(format!("Memcached touch error: {}", e)))?;

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memcached_ttl_and_server_configuration() {
        assert_eq!(
            MemcachedDriver::expiration(Duration::from_millis(10)).unwrap(),
            1
        );
        assert_eq!(
            MemcachedDriver::expiration(Duration::from_secs(2_592_000)).unwrap(),
            2_592_000
        );
        assert!(MemcachedDriver::expiration(Duration::from_secs(2_592_001)).unwrap() > 2_592_001);
        assert!(MemcachedDriver::expiration(Duration::MAX).is_err());
        assert!(MemcachedDriver::new(vec![], "test".into()).is_err());
    }

    #[test]
    fn memcached_rejects_remote_and_unenforceable_tls_before_connecting() {
        for url in [
            "memcache+tls://127.0.0.1:11211",
            "memcache://127.0.0.1:11211?verify_mode=none",
            "memcache://example.test:11211",
            "memcache+tcp://example.test:11211",
            "memcache+udp://example.test:11211",
        ] {
            assert!(MemcachedDriver::validate_local_url(url).is_err(), "{url}");
        }
        assert!(MemcachedDriver::validate_local_url("memcache://127.0.0.1:11211").is_ok());
        assert!(MemcachedDriver::validate_local_url("memcache+tcp://[::1]:11211").is_ok());
        #[cfg(unix)]
        assert!(MemcachedDriver::validate_local_url("memcache+unix:///tmp/memcached.sock").is_ok());
    }

    #[tokio::test]
    #[ignore = "requires RF_MEMCACHED_TEST_URL"]
    async fn test_memcached_basic_operations() {
        let driver = MemcachedDriver::new(
            vec![std::env::var("RF_MEMCACHED_TEST_URL")
                .expect("set RF_MEMCACHED_TEST_URL for an isolated test server")],
            format!("rf-test-{}", std::process::id()),
        )
        .expect("Failed to create Memcached driver");

        // Test set and get
        driver
            .set("test_key", &"test_value", Duration::from_secs(60))
            .await
            .unwrap();

        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, Some("test_value".to_string()));

        assert!(driver.exists("test_key").await.unwrap());
        assert!(
            Cache::touch(&driver, "test_key", Duration::from_secs(3_000_000))
                .await
                .unwrap()
        );
        assert!(driver.exists("test_key").await.unwrap());

        // Test delete
        driver.delete("test_key").await.unwrap();
        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, None);
        assert!(!driver.exists("test_key").await.unwrap());
        driver
            .set("test_key", &"old", Duration::from_secs(10))
            .await
            .unwrap();
        driver
            .set("test_key", &"zero", Duration::ZERO)
            .await
            .unwrap();
        assert!(!driver.exists("test_key").await.unwrap());
        let too_long = "x".repeat(251);
        assert!(driver.get::<String>(&too_long).await.is_err());
        assert!(driver.exists(&too_long).await.is_err());
    }

    #[tokio::test]
    #[ignore = "requires RF_MEMCACHED_TEST_URL"]
    async fn test_memcached_increment() {
        let driver = MemcachedDriver::new(
            vec![std::env::var("RF_MEMCACHED_TEST_URL")
                .expect("set RF_MEMCACHED_TEST_URL for an isolated test server")],
            format!("rf-test-{}", std::process::id()),
        )
        .expect("Failed to create Memcached driver");

        // Initialize counter
        driver
            .set("counter", &0u64, Duration::from_secs(60))
            .await
            .unwrap();

        // Increment
        let result = MemcachedOps::increment(&driver, "counter", 5)
            .await
            .unwrap();
        assert_eq!(result, 5);

        // Increment again
        let result = MemcachedOps::increment(&driver, "counter", 3)
            .await
            .unwrap();
        assert_eq!(result, 8);

        let result = MemcachedOps::decrement(&driver, "counter", 2)
            .await
            .unwrap();
        assert_eq!(result, 6);

        // Clean up
        driver.delete("counter").await.unwrap();
    }
}
