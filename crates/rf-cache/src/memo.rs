//! Memoization scoped to one request or job.

use crate::{Cache, CacheError, CacheFacade, CacheResult, IntoTtl, GLOBAL_CACHE};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

tokio::task_local! {
    static ACTIVE: Arc<MemoScope>;
}

#[derive(Default)]
struct MemoScope {
    stores: Mutex<HashMap<Option<String>, Arc<Mutex<Entries>>>>,
}

/// Run one async request or job with a fresh cache memo.
pub async fn with_memo_scope<F: Future>(future: F) -> F::Output {
    ACTIVE.scope(Arc::default(), future).await
}

/// Run a synchronous request or job with a fresh cache memo.
pub fn with_memo_scope_sync<T>(run: impl FnOnce() -> T) -> T {
    ACTIVE.sync_scope(Arc::default(), run)
}

// None is a cached miss. Retaining the original serialized bytes preserves
// the backend's normal deserialization, including large JSON integers.
type MemoValue = Option<Arc<[u8]>>;

#[derive(Default)]
struct Entries {
    values: HashMap<String, MemoValue>,
    revision: u64,
    writers: usize,
}

enum Read {
    Hit(MemoValue),
    Load(Option<u64>),
}

impl Entries {
    fn read(&self, key: &str) -> Read {
        match self.values.get(key) {
            Some(value) => Read::Hit(value.clone()),
            None => Read::Load((self.writers == 0).then_some(self.revision)),
        }
    }

    fn remember(&mut self, key: &str, revision: Option<u64>, value: MemoValue) -> MemoValue {
        if self.writers == 0 && revision == Some(self.revision) {
            return self.values.entry(key.to_owned()).or_insert(value).clone();
        }
        value
    }
}

struct Mutation(Arc<Mutex<Entries>>);

impl Drop for Mutation {
    fn drop(&mut self) {
        self.0.lock().unwrap().writers -= 1;
    }
}

#[derive(Clone)]
enum Backend {
    Default,
    #[cfg(feature = "redis-backend")]
    Named(crate::CacheStore),
}

impl Backend {
    fn read(&self, key: &str) -> CacheResult<MemoValue> {
        let bytes = match self {
            Self::Default => GLOBAL_CACHE.read().unwrap().get_serialized(key)?,
            #[cfg(feature = "redis-backend")]
            Self::Named(store) => store.get_serialized(key)?,
        };
        Ok(bytes.map(Arc::from))
    }

    fn write(&self, key: &str, data: Vec<u8>, ttl: Duration) -> CacheResult<()> {
        match self {
            Self::Default => GLOBAL_CACHE.read().unwrap().put_serialized(key, data, ttl),
            #[cfg(feature = "redis-backend")]
            Self::Named(store) => store.put_serialized(key, data, ttl),
        }
    }
}

/// A blocking cache handle sharing the current request or job's memo.
///
/// Acquire it from [`CacheFacade::memo`] or a named store. Handles and their
/// clones only operate in the scope where they were acquired.
#[derive(Clone)]
pub struct MemoizedCache {
    backend: Backend,
    scope: Weak<MemoScope>,
    entries: Weak<Mutex<Entries>>,
}

impl MemoizedCache {
    fn new(backend: Backend, name: Option<String>) -> CacheResult<Self> {
        ACTIVE
            .try_with(|scope| {
                let mut stores = scope.stores.lock().unwrap();
                let entries = stores.entry(name).or_default();
                Self {
                    backend,
                    scope: Arc::downgrade(scope),
                    entries: Arc::downgrade(entries),
                }
            })
            .map_err(|_| inactive_scope())
    }

    pub(crate) fn default_store() -> CacheResult<Self> {
        Self::new(Backend::Default, None)
    }

    #[cfg(feature = "redis-backend")]
    pub(crate) fn named(store: crate::CacheStore) -> CacheResult<Self> {
        let name = store.redis_prefix().to_owned();
        Self::new(Backend::Named(store), Some(name))
    }

    fn active(&self) -> CacheResult<Arc<MemoScope>> {
        ACTIVE
            .try_with(|scope| {
                if self.scope.as_ptr() == Arc::as_ptr(scope) {
                    Ok(Arc::clone(scope))
                } else {
                    Err(inactive_scope())
                }
            })
            .map_err(|_| inactive_scope())?
    }

    fn entries(&self) -> CacheResult<Arc<Mutex<Entries>>> {
        self.active()?;
        self.entries.upgrade().ok_or_else(inactive_scope)
    }

    fn mutate(&self, key: Option<&str>) -> CacheResult<Mutation> {
        let entries = self.entries()?;
        {
            let mut entries = entries.lock().unwrap();
            entries.revision = entries.revision.wrapping_add(1);
            entries.writers += 1;
            if let Some(key) = key {
                entries.values.remove(key);
            } else {
                entries.values.clear();
            }
        }
        Ok(Mutation(entries))
    }

    fn get_bytes(&self, key: &str) -> CacheResult<MemoValue> {
        let entries = self.entries()?;
        let read = entries.lock().unwrap().read(key);
        match read {
            Read::Hit(value) => Ok(value),
            Read::Load(revision) => {
                let value = self.backend.read(key)?;
                Ok(entries.lock().unwrap().remember(key, revision, value))
            }
        }
    }

    /// Read a value, including previously memoized misses.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> CacheResult<Option<T>> {
        decode(self.get_bytes(key)?)
    }

    /// Test for an entry, sharing the memo used by `get`.
    pub fn has(&self, key: &str) -> CacheResult<bool> {
        Ok(self.get_bytes(key)?.is_some())
    }

    /// Store the value in the underlying cache and invalidate the memo entry.
    pub fn put<T: Serialize>(&self, key: &str, value: T, ttl: impl IntoTtl) -> CacheResult<()> {
        let _mutation = self.mutate(Some(key))?;
        self.backend
            .write(key, encode(&value)?, ttl.into_duration())
    }

    /// Store the value with the facade's long-lived TTL.
    pub fn forever<T: Serialize>(&self, key: &str, value: T) -> CacheResult<()> {
        self.put(key, value, Duration::from_secs(365 * 24 * 3600))
    }

    /// Remove the key from the store and invalidate the memo entry.
    pub fn forget(&self, key: &str) -> CacheResult<()> {
        let _mutation = self.mutate(Some(key))?;
        match &self.backend {
            Backend::Default => CacheFacade::forget(key),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.forget(key),
        }
    }

    /// Change expiry in the store and invalidate the memo entry.
    pub fn touch(&self, key: &str, ttl: impl IntoTtl) -> CacheResult<bool> {
        let _mutation = self.mutate(Some(key))?;
        match &self.backend {
            Backend::Default => CacheFacade::touch(key, ttl),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.touch(key, ttl),
        }
    }

    /// Flush this store and its local memo.
    pub fn flush(&self) -> CacheResult<()> {
        let _mutation = self.mutate(None)?;
        match &self.backend {
            Backend::Default => CacheFacade::flush(),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.flush(),
        }
    }

    /// Insert only when the underlying store has no entry for the key.
    pub fn add<T: Serialize + Sync>(
        &self,
        key: &str,
        value: T,
        ttl: impl IntoTtl,
    ) -> CacheResult<bool> {
        let _mutation = self.mutate(Some(key))?;
        match &self.backend {
            Backend::Default => CacheFacade::add(key, value, ttl),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.add(key, value, ttl),
        }
    }

    /// Read and remove the value from the store, bypassing the memo.
    pub fn pull<T: DeserializeOwned + Send + 'static>(&self, key: &str) -> CacheResult<Option<T>> {
        let _mutation = self.mutate(Some(key))?;
        match &self.backend {
            Backend::Default => CacheFacade::pull(key),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.pull(key),
        }
    }

    /// Increment the backend value and invalidate the memo entry.
    pub fn increment(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let _mutation = self.mutate(Some(key))?;
        match &self.backend {
            Backend::Default => CacheFacade::increment(key, amount),
            #[cfg(feature = "redis-backend")]
            Backend::Named(store) => store.increment(key, amount),
        }
    }

    /// Decrement the backend value and invalidate the memo entry.
    pub fn decrement(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let amount = amount
            .checked_neg()
            .ok_or_else(|| CacheError::Backend("Cache decrement is out of range".into()))?;
        self.increment(key, amount)
    }

    /// Read or populate the underlying store, with a synchronous factory.
    ///
    /// The factory runs on the calling thread and may use this cache. For an
    /// async factory, use the async adapter's `Cache::remember` instead.
    pub fn remember<T: Serialize + DeserializeOwned>(
        &self,
        key: &str,
        ttl: impl IntoTtl,
        load: impl FnOnce() -> CacheResult<T>,
    ) -> CacheResult<T> {
        let _mutation = self.mutate(Some(key))?;
        if let Some(value) = decode(self.backend.read(key)?)? {
            return Ok(value);
        }
        let value = load()?;
        self.backend
            .write(key, encode(&value)?, ttl.into_duration())?;
        Ok(value)
    }

    /// Read or populate the underlying store using the facade's long-lived TTL.
    pub fn remember_forever<T: Serialize + DeserializeOwned>(
        &self,
        key: &str,
        load: impl FnOnce() -> CacheResult<T>,
    ) -> CacheResult<T> {
        self.remember(key, Duration::from_secs(365 * 24 * 3600), load)
    }

    /// Use the async cache trait with this handle's existing scope and store.
    pub fn into_async(self) -> AsyncMemoizedCache {
        AsyncMemoizedCache(self)
    }
}

/// An async cache backed by the active request or job's memo.
///
/// Cached reads finish in the calling task. Backend operations run through the
/// existing blocking facade on a Tokio blocking worker, keeping the executor
/// free and preserving named stores' dedicated Redis runtime and deadline.
#[derive(Clone)]
pub struct AsyncMemoizedCache(MemoizedCache);

impl AsyncMemoizedCache {
    async fn run<T: Send + 'static>(
        &self,
        operation: impl FnOnce(MemoizedCache) -> CacheResult<T> + Send + 'static,
    ) -> CacheResult<T> {
        let scope = self.0.active()?;
        let cache = self.0.clone();
        let executor = tokio::runtime::Handle::try_current()
            .map_err(|_| CacheError::Backend("Async cache memo requires a Tokio runtime".into()))?;
        executor
            .spawn_blocking(move || ACTIVE.sync_scope(scope, || operation(cache)))
            .await
            .map_err(|_| {
                CacheError::Backend("Cache worker could not complete the operation".into())
            })?
    }

    async fn get_bytes(&self, key: &str) -> CacheResult<MemoValue> {
        let entries = self.0.entries()?;
        let read = entries.lock().unwrap().read(key);
        match read {
            Read::Hit(value) => Ok(value),
            Read::Load(revision) => {
                let owned_key = key.to_owned();
                let value = self
                    .run(move |cache| cache.backend.read(&owned_key))
                    .await?;
                Ok(entries.lock().unwrap().remember(key, revision, value))
            }
        }
    }
}

#[async_trait::async_trait]
impl Cache for AsyncMemoizedCache {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        decode(self.get_bytes(key).await?)
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        let mutation = self.0.mutate(Some(key))?;
        let key = key.to_owned();
        let data = encode(value)?;
        self.run(move |cache| {
            let _mutation = mutation;
            cache.backend.write(&key, data, ttl)
        })
        .await
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        let key = key.to_owned();
        self.run(move |cache| cache.forget(&key)).await
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        Ok(self.get_bytes(key).await?.is_some())
    }

    async fn flush(&self) -> CacheResult<()> {
        self.run(|cache| cache.flush()).await
    }

    async fn remember<T, F, Fut>(&self, key: &str, ttl: Duration, load: F) -> CacheResult<T>
    where
        T: Serialize + DeserializeOwned + Send + Sync + 'static,
        F: FnOnce() -> Fut + Send,
        Fut: Future<Output = CacheResult<T>> + Send,
    {
        let mutation = self.0.mutate(Some(key))?;
        let owned_key = key.to_owned();
        if let Some(value) = decode(
            self.run(move |cache| cache.backend.read(&owned_key))
                .await?,
        )? {
            return Ok(value);
        }
        let value = load().await?;
        let data = encode(&value)?;
        let key = key.to_owned();
        self.run(move |cache| {
            let _mutation = mutation;
            cache.backend.write(&key, data, ttl)
        })
        .await?;
        Ok(value)
    }

    async fn increment(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let key = key.to_owned();
        self.run(move |cache| cache.increment(&key, amount)).await
    }

    async fn decrement(&self, key: &str, amount: i64) -> CacheResult<i64> {
        let key = key.to_owned();
        self.run(move |cache| cache.decrement(&key, amount)).await
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        let key = key.to_owned();
        self.run(move |cache| cache.touch(&key, ttl)).await
    }
}

fn encode(value: impl Serialize) -> CacheResult<Vec<u8>> {
    serde_json::to_vec(&value)
        .map_err(|_| CacheError::Serialization("Could not encode cache value".into()))
}

fn decode<T: DeserializeOwned>(value: MemoValue) -> CacheResult<Option<T>> {
    value
        .map(|bytes| {
            serde_json::from_slice(&bytes)
                .map_err(|_| CacheError::Deserialization("Could not decode cache value".into()))
        })
        .transpose()
}

fn inactive_scope() -> CacheError {
    CacheError::Backend("Cache memo requires its originating request or job scope".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_started_before_mutation_cannot_repopulate_the_memo() {
        with_memo_scope_sync(|| {
            let cache = MemoizedCache::default_store().unwrap();
            let state = cache.entries().unwrap();
            let Read::Load(revision) = state.lock().unwrap().read("key") else {
                panic!("new memo entry must be cold");
            };
            {
                let _mutation = cache.mutate(Some("key")).unwrap();
                assert!(matches!(
                    state.lock().unwrap().read("key"),
                    Read::Load(None)
                ));
            }
            let old = Some(Arc::from(&b"\"old\""[..]));
            let result = state.lock().unwrap().remember("key", revision, old);
            assert!(result.is_some());
            assert!(matches!(
                state.lock().unwrap().read("key"),
                Read::Load(Some(_))
            ));
        });
    }
}
