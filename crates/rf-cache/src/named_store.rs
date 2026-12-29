use crate::{AsyncBridge, BridgedCache, CacheError, CacheResult, IntoTtl, RedisCache};
use once_cell::sync::Lazy;
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::{hash_map::Entry, HashMap},
    sync::RwLock,
    time::Duration,
};

const REDIS_TIMEOUT: Duration = Duration::from_secs(5);
static STORES: Lazy<RwLock<HashMap<String, CacheStore>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
static BRIDGE: Lazy<AsyncBridge> = Lazy::new(AsyncBridge::new);

/// A synchronous handle to an explicitly selected Redis cache store.
///
/// This handle can be cloned and used from either synchronous code or Tokio.
/// Calls block until the Redis operation returns or times out.
#[derive(Clone)]
pub struct CacheStore {
    backend: BridgedCache<RedisCache>,
}

impl CacheStore {
    /// Return the prefix to pass to an independent async `RedisCache` client
    /// that needs to access this store's entries.
    pub fn redis_prefix(&self) -> &str {
        self.backend.inner().prefix()
    }

    /// Use this named store through the current request or job's memo.
    pub fn memo(&self) -> CacheResult<crate::MemoizedCache> {
        crate::MemoizedCache::named(self.clone())
    }

    /// Use the async cache trait with the same current-scope memo.
    pub fn memo_async(&self) -> CacheResult<crate::AsyncMemoizedCache> {
        self.memo().map(crate::MemoizedCache::into_async)
    }

    pub(crate) fn get_serialized(&self, key: &str) -> CacheResult<Option<Vec<u8>>> {
        let cache = self.backend.inner().clone();
        let key = key.to_owned();
        self.backend
            .run(async move { cache.get_serialized(&key).await })
            .map_err(redact)
    }

    pub(crate) fn put_serialized(
        &self,
        key: &str,
        data: Vec<u8>,
        ttl: Duration,
    ) -> CacheResult<()> {
        let cache = self.backend.inner().clone();
        let key = key.to_owned();
        self.backend
            .run(async move { cache.set_serialized(&key, data, ttl).await })
            .map_err(redact)
    }

    pub(crate) fn increment(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let cache = self.backend.inner().clone();
        let key = key.to_owned();
        self.backend
            .run(async move { cache.increment_serialized(&key, amount).await })
            .map_err(redact)
    }

    /// Read and deserialize a cache entry.
    pub fn get<T: DeserializeOwned + Send + 'static>(&self, key: &str) -> CacheResult<Option<T>> {
        self.backend.get(key).map_err(redact)
    }

    /// Store a value with a TTL. Integer TTLs are seconds.
    pub fn put<T: Serialize>(&self, key: &str, value: T, ttl: impl IntoTtl) -> CacheResult<()> {
        self.put_serialized(key, serialize(value)?, ttl.into_duration())
    }

    /// Delete a key in this store.
    pub fn forget(&self, key: &str) -> CacheResult<()> {
        self.backend.forget(key).map_err(redact)
    }

    /// Check whether this store has an unexpired entry.
    pub fn has(&self, key: &str) -> CacheResult<bool> {
        self.backend.has(key).map_err(redact)
    }

    /// Update the expiry of an existing entry without rewriting it.
    pub fn touch(&self, key: &str, ttl: impl IntoTtl) -> CacheResult<bool> {
        self.backend.touch(key, ttl).map_err(redact)
    }

    /// Delete the entries under this store's Redis prefix.
    pub fn flush(&self) -> CacheResult<()> {
        self.backend.flush().map_err(redact)
    }

    /// Atomically store a value if the key is absent. A zero TTL returns false.
    pub fn add<T: Serialize>(&self, key: &str, value: T, ttl: impl IntoTtl) -> CacheResult<bool> {
        let ttl = ttl.into_duration();
        if ttl.is_zero() {
            return Ok(false);
        }
        let cache = self.backend.inner().clone();
        let key = key.to_owned();
        let data = serialize(value)?;
        self.backend
            .run(async move { cache.add_serialized(&key, data, ttl).await })
            .map_err(redact)
    }

    /// Atomically retrieve and remove an entry. A type mismatch after retrieval
    /// returns a deserialization error and the entry has already been consumed.
    pub fn pull<T: DeserializeOwned + Send + 'static>(&self, key: &str) -> CacheResult<Option<T>> {
        let cache = self.backend.inner().clone();
        let key = key.to_owned();
        self.backend
            .run(async move { cache.pull(&key).await })
            .map_err(redact)
    }
}

pub(crate) fn register(name: &str, url: &str, namespace: &str) -> CacheResult<()> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(backend_error("Invalid cache store name"));
    }
    if namespace.trim().is_empty() || namespace.chars().any(char::is_control) {
        return Err(backend_error("Invalid cache store namespace"));
    }

    let registry_error = |_| backend_error("Cache store registry is unavailable");
    if STORES.read().map_err(registry_error)?.contains_key(name) {
        return Err(backend_error("Cache store is already registered"));
    }

    // The length separates namespaces containing ':' from the store name.
    // Names cannot contain ':', so no named store's prefix can contain another.
    let prefix = format!("rf-cache:store:{}:{namespace}:{name}", namespace.len());
    let url = url.to_owned();
    let driver = BRIDGE.block_on(async move {
        tokio::time::timeout(REDIS_TIMEOUT, RedisCache::new(&url, &prefix))
            .await
            .map_err(|_| backend_error("Cache store connection timed out"))?
            .map_err(|_| backend_error("Could not connect to cache store"))
    })?;
    let store = CacheStore {
        backend: BridgedCache::with_bridge(driver, BRIDGE.clone()).with_timeout(REDIS_TIMEOUT),
    };

    match STORES
        .write()
        .map_err(|_| backend_error("Cache store registry is unavailable"))?
        .entry(name.to_owned())
    {
        Entry::Vacant(entry) => {
            entry.insert(store);
            Ok(())
        }
        Entry::Occupied(_) => Err(backend_error("Cache store is already registered")),
    }
}

pub(crate) fn lookup(name: &str) -> CacheResult<CacheStore> {
    STORES
        .read()
        .map_err(|_| backend_error("Cache store registry is unavailable"))?
        .get(name)
        .cloned()
        .ok_or_else(|| backend_error("Unknown cache store"))
}

fn serialize(value: impl Serialize) -> CacheResult<Vec<u8>> {
    serde_json::to_vec(&value)
        .map_err(|_| CacheError::Serialization("Could not encode cache value".into()))
}

fn redact(error: CacheError) -> CacheError {
    match error {
        CacheError::Serialization(_) => {
            CacheError::Serialization("Could not encode cache value".into())
        }
        CacheError::Deserialization(_) => {
            CacheError::Deserialization("Could not decode cache value".into())
        }
        CacheError::Backend(_) => backend_error("Redis cache operation failed"),
        CacheError::LockFailed => CacheError::LockFailed,
    }
}

fn backend_error(message: &str) -> CacheError {
    CacheError::Backend(message.into())
}
