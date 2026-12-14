//! Batch related lookups and coalesce requests for the same key.

use futures::future::{join_all, try_join_all, BoxFuture};
use std::{
    any::{Any, TypeId},
    collections::{HashMap, HashSet},
    future::Future,
    hash::Hash,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tokio::sync::oneshot;

/// Explicit batch loader interface for callers that load their own batches.
pub trait BatchLoader<K, V>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    V: Send + Sync + Clone + 'static,
{
    type Error: std::error::Error + Send + Sync + 'static;

    fn batch_load<'loader, 'keys, 'call>(
        &'loader self,
        keys: &'keys [K],
    ) -> BoxFuture<'call, Result<HashMap<K, V>, Self::Error>>
    where
        'loader: 'call,
        'keys: 'call,
        Self: 'call;
}

/// Load a batch of unique keys. Omit keys that were not found.
pub trait Loader<K>: Send + Sync + 'static
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
{
    type Value: Send + Sync + Clone + 'static;
    type Error: Send + Clone + 'static;

    fn load(
        &self,
        keys: &[K],
    ) -> impl Future<Output = Result<HashMap<K, Self::Value>, Self::Error>> + Send;
}

/// Whether to retain successful results between batches.
pub trait CachePolicy: Send + Sync + 'static {
    const ENABLED: bool;
}

/// Coalesce in-flight requests without retaining completed values.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoCache;

impl CachePolicy for NoCache {
    const ENABLED: bool = false;
}

/// Keep successful values for the lifetime of the loader. Prefer request scope.
#[derive(Debug, Default, Clone, Copy)]
pub struct HashMapCache;

impl HashMapCache {
    pub fn new() -> Self {
        Self
    }
}

impl CachePolicy for HashMapCache {
    const ENABLED: bool = true;
}

type Reply<V, E> = Result<Option<V>, E>;

/// A failed batch dispatch or an error reported by its loader.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError<E> {
    #[error("DataLoader dispatch did not complete")]
    DispatchCancelled,
    #[error("{0}")]
    Loader(E),
}

struct Requests<K, V, E> {
    queued: Vec<K>,
    waiters: HashMap<K, Vec<oneshot::Sender<Reply<V, E>>>>,
    cache: HashMap<K, V>,
    cache_enabled: bool,
}

impl<K, V, E> Default for Requests<K, V, E> {
    fn default() -> Self {
        Self {
            queued: Vec::new(),
            waiters: HashMap::new(),
            cache: HashMap::new(),
            cache_enabled: true,
        }
    }
}

struct Inner<T> {
    loader: T,
    // One loader can implement Loader for multiple key types.
    requests: Mutex<HashMap<TypeId, Box<dyn Any + Send + Sync>>>,
    cache_enabled: AtomicBool,
}

impl<T> Inner<T> {
    fn with_requests<K, R>(
        &self,
        apply: impl FnOnce(&mut Requests<K, T::Value, T::Error>) -> R,
    ) -> R
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        let mut requests = self.requests.lock().expect("DataLoader state poisoned");
        let typed = requests
            .entry(TypeId::of::<K>())
            .or_insert_with(|| Box::new(Requests::<K, T::Value, T::Error>::default()));
        apply(
            typed
                .downcast_mut()
                .expect("DataLoader key types must match"),
        )
    }

    fn cache_enabled<K>(&self, requests: &Requests<K, T::Value, T::Error>) -> bool
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        requests.cache_enabled && self.cache_enabled.load(Ordering::Relaxed)
    }
}

/// Batch concurrent lookups using the supplied task spawner, such as `tokio::spawn`.
///
/// Dispatch tasks run on a Tokio runtime with a timer. Loader errors are returned
/// to every affected caller. An abandoned dispatch, including one dropped
/// after a loader panics, returns [LoadError::DispatchCancelled] to its waiters.
pub struct DataLoader<T, C = NoCache> {
    inner: Arc<Inner<T>>,
    spawner: Box<dyn Fn(BoxFuture<'static, ()>) + Send + Sync>,
    policy: std::marker::PhantomData<C>,
    delay: Duration,
    max_batch_size: usize,
}

impl<T> DataLoader<T> {
    pub fn new<S, R>(loader: T, spawner: S) -> Self
    where
        S: Fn(BoxFuture<'static, ()>) -> R + Send + Sync + 'static,
    {
        Self::with_cache(loader, spawner, NoCache)
    }
}

impl<T, C: CachePolicy> DataLoader<T, C> {
    pub fn with_cache<S, R>(loader: T, spawner: S, _cache: C) -> Self
    where
        S: Fn(BoxFuture<'static, ()>) -> R + Send + Sync + 'static,
    {
        Self {
            inner: Arc::new(Inner {
                loader,
                requests: Mutex::new(HashMap::new()),
                cache_enabled: AtomicBool::new(true),
            }),
            spawner: Box::new(move |task| {
                spawner(task);
            }),
            policy: std::marker::PhantomData,
            delay: Duration::from_millis(1),
            max_batch_size: 1000,
        }
    }

    /// Set the window for collecting keys before dispatch.
    #[must_use]
    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Set the maximum number of keys per loader call. A zero limit becomes one.
    #[must_use]
    pub fn max_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = max_batch_size.max(1);
        self
    }

    pub fn loader(&self) -> &T {
        &self.inner.loader
    }

    pub fn enable_all_cache(&self, enable: bool) {
        self.inner.cache_enabled.store(enable, Ordering::Relaxed);
    }

    pub fn enable_cache<K>(&self, enable: bool)
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        self.inner.with_requests::<K, _>(|requests| {
            requests.cache_enabled = enable;
        });
    }

    pub async fn load_one<K>(&self, key: K) -> Result<Option<T::Value>, LoadError<T::Error>>
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        let mut values = self.load_many([key.clone()]).await?;
        Ok(values.remove(&key))
    }

    pub async fn load_many<K, I>(
        &self,
        keys: I,
    ) -> Result<HashMap<K, T::Value>, LoadError<T::Error>>
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        I: IntoIterator<Item = K>,
        T: Loader<K>,
    {
        let keys: HashSet<_> = keys.into_iter().collect();
        let (cached, waiting, start_dispatch) = self.inner.with_requests::<K, _>(|requests| {
            let use_cache = C::ENABLED && self.inner.cache_enabled(requests);
            let was_empty = requests.queued.is_empty();
            let mut cached = HashMap::new();
            let mut waiting = Vec::new();
            for key in keys {
                if let Some(value) = requests.cache.get(&key).filter(|_| use_cache) {
                    cached.insert(key, value.clone());
                    continue;
                }
                let (sender, receiver) = oneshot::channel();
                requests
                    .waiters
                    .entry(key.clone())
                    .or_insert_with(|| {
                        requests.queued.push(key.clone());
                        Vec::new()
                    })
                    .push(sender);
                waiting.push((key, receiver));
            }
            (cached, waiting, was_empty && !requests.queued.is_empty())
        });
        if start_dispatch {
            self.dispatch::<K>();
        }

        let values = try_join_all(waiting.into_iter().map(|(key, receiver)| async move {
            let value = receiver
                .await
                .map_err(|_| LoadError::DispatchCancelled)?
                .map_err(LoadError::Loader)?;
            Ok::<_, LoadError<T::Error>>(value.map(|value| (key, value)))
        }))
        .await?;

        let mut results = cached;
        results.extend(values.into_iter().flatten());
        Ok(results)
    }

    fn dispatch<K>(&self)
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        let delay = self.delay;
        let max_batch_size = self.max_batch_size;
        let window = Dispatch::<T, K> {
            inner: self.inner.clone(),
            keys: DispatchKeys::Queued,
        };
        (self.spawner)(Box::pin(async move {
            tokio::time::sleep(delay).await;
            let batches = window.take_batches(max_batch_size);
            join_all(batches.into_iter().map(|batch| batch.load(C::ENABLED))).await;
        }));
    }

    /// Seed the cache with successful values. Has no effect with `NoCache`.
    pub async fn feed_many<K, I>(&self, values: I)
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        I: IntoIterator<Item = (K, T::Value)>,
        T: Loader<K>,
    {
        if C::ENABLED {
            self.inner.with_requests::<K, _>(|requests| {
                requests.cache.extend(values);
            });
        }
    }

    pub async fn feed_one<K>(&self, key: K, value: T::Value)
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        self.feed_many([(key, value)]).await;
    }

    pub fn clear<K>(&self)
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        self.inner
            .with_requests::<K, _>(|requests| requests.cache.clear());
    }

    pub fn get_cached_values<K>(&self) -> HashMap<K, T::Value>
    where
        K: Send + Sync + Hash + Eq + Clone + 'static,
        T: Loader<K>,
    {
        self.inner
            .with_requests::<K, _>(|requests| requests.cache.clone())
    }
}

// If a dispatch is dropped, release its waiting senders and let later calls
// schedule the same keys again. One guard owns each outstanding batch.
enum DispatchKeys<K> {
    Queued,
    Batch(Vec<K>),
    Settled,
}

struct Dispatch<T, K>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    T: Loader<K>,
{
    inner: Arc<Inner<T>>,
    keys: DispatchKeys<K>,
}

impl<T, K> Dispatch<T, K>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    T: Loader<K>,
{
    fn take_batches(mut self, size: usize) -> Vec<Self> {
        let keys = self
            .inner
            .with_requests::<K, _>(|requests| std::mem::take(&mut requests.queued));
        self.keys = DispatchKeys::Settled;
        keys.chunks(size)
            .map(|keys| Self {
                inner: self.inner.clone(),
                keys: DispatchKeys::Batch(keys.to_vec()),
            })
            .collect()
    }

    async fn load(mut self, cache: bool) {
        let DispatchKeys::Batch(keys) = &self.keys else {
            unreachable!("only formed batches can load keys");
        };
        let result = self.inner.loader.load(keys).await;
        self.inner.with_requests::<K, _>(|requests| {
            let use_cache = cache && self.inner.cache_enabled(requests);
            for key in keys {
                let reply = match &result {
                    Ok(values) => {
                        let value = values.get(key).cloned();
                        if let Some(value) = value.as_ref().filter(|_| use_cache) {
                            requests.cache.insert(key.clone(), value.clone());
                        }
                        Ok(value)
                    }
                    Err(error) => Err(error.clone()),
                };
                if let Some(waiters) = requests.waiters.remove(key) {
                    for waiter in waiters {
                        let _ = waiter.send(reply.clone());
                    }
                }
            }
        });
        self.keys = DispatchKeys::Settled;
    }
}

impl<T, K> Drop for Dispatch<T, K>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    T: Loader<K>,
{
    fn drop(&mut self) {
        if matches!(self.keys, DispatchKeys::Settled) {
            return;
        }
        self.inner.with_requests::<K, _>(|requests| {
            let keys = match std::mem::replace(&mut self.keys, DispatchKeys::Settled) {
                DispatchKeys::Queued => std::mem::take(&mut requests.queued),
                DispatchKeys::Batch(keys) => keys,
                DispatchKeys::Settled => unreachable!("already checked for a settled dispatch"),
            };
            for key in keys {
                requests.waiters.remove(&key);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{pin_mut, poll};
    use std::collections::BTreeSet;
    use tokio::sync::Notify;

    #[derive(Default)]
    struct TestLoader {
        calls: Mutex<Vec<Vec<u32>>>,
        started: Notify,
        release: Notify,
    }

    impl Loader<u32> for TestLoader {
        type Value = u32;
        type Error = &'static str;

        async fn load(&self, keys: &[u32]) -> Result<HashMap<u32, u32>, Self::Error> {
            self.calls.lock().unwrap().push(keys.to_vec());
            if keys.contains(&1) {
                self.started.notify_one();
                self.release.notified().await;
            }
            if keys.contains(&3) {
                return Err("query failed");
            }
            Ok(keys
                .iter()
                .filter(|&&key| key != 0)
                .map(|&key| (key, key * 10))
                .collect())
        }
    }

    #[async_trait::async_trait]
    impl BatchLoader<u32, u32> for TestLoader {
        type Error = std::io::Error;

        async fn batch_load(&self, keys: &[u32]) -> Result<HashMap<u32, u32>, Self::Error> {
            self.load(keys).await.map_err(std::io::Error::other)
        }
    }

    #[tokio::test]
    async fn batch_loader_remains_compatible_with_async_trait_and_trait_objects() {
        let loader = TestLoader::default();
        let loader: &dyn BatchLoader<u32, u32, Error = std::io::Error> = &loader;
        assert_eq!(
            loader.batch_load(&[4]).await.unwrap(),
            HashMap::from([(4, 40)])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn batches_keys_and_coalesces_requests_before_and_during_load() {
        let loader = DataLoader::new(TestLoader::default(), tokio::spawn);
        let first = loader.load_many([1, 1, 2]);
        let overlap = loader.load_one(2);
        pin_mut!(first, overlap);
        assert!(poll!(&mut first).is_pending());
        assert!(poll!(&mut overlap).is_pending());
        loader.loader().started.notified().await;

        let in_flight = loader.load_one(1);
        pin_mut!(in_flight);
        assert!(poll!(&mut in_flight).is_pending());

        // A new batch can finish while the original loader call is blocked.
        assert_eq!(loader.load_one(4).await.unwrap(), Some(40));
        loader.loader().release.notify_one();

        assert_eq!(first.await.unwrap(), HashMap::from([(1, 10), (2, 20)]));
        assert_eq!(overlap.await.unwrap(), Some(20));
        assert_eq!(in_flight.await.unwrap(), Some(10));

        let calls = loader.loader().calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].iter().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([1, 2])
        );
        assert_eq!(calls[0].len(), 2);
        assert_eq!(calls[1], [4]);
    }

    #[tokio::test(start_paused = true)]
    async fn enforces_batch_size_and_does_not_cache_without_opt_in() {
        let loader = DataLoader::new(TestLoader::default(), tokio::spawn).max_batch_size(2);
        loader.feed_one(4, 99).await;
        let rows = loader.load_many([0, 2, 4, 5, 6]).await.unwrap();
        assert_eq!(rows, HashMap::from([(2, 20), (4, 40), (5, 50), (6, 60)]));
        assert_eq!(loader.load_one(4).await.unwrap(), Some(40));
        let calls = loader.loader().calls.lock().unwrap();
        assert_eq!(calls.len(), 4);
        assert!(calls.iter().all(|keys| keys.len() <= 2));
        assert_eq!(calls.iter().filter(|keys| keys.contains(&4)).count(), 2);
        assert!(loader.get_cached_values::<u32>().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn caches_successes_and_retries_errors_and_missing_keys() {
        let loader =
            DataLoader::with_cache(TestLoader::default(), tokio::spawn, HashMapCache::new());
        loader.feed_one(4, 99).await;
        assert_eq!(loader.load_one(4).await.unwrap(), Some(99));
        loader.clear::<u32>();
        assert_eq!(loader.load_one(4).await.unwrap(), Some(40));
        assert_eq!(loader.load_one(4).await.unwrap(), Some(40));

        let (one, two) = tokio::join!(loader.load_one(3), loader.load_one(3));
        assert_eq!(one, Err(LoadError::Loader("query failed")));
        assert_eq!(two, Err(LoadError::Loader("query failed")));
        assert_eq!(
            loader.load_one(3).await,
            Err(LoadError::Loader("query failed"))
        );
        assert_eq!(loader.load_one(0).await, Ok(None));
        assert_eq!(loader.load_one(0).await, Ok(None));
        assert_eq!(loader.get_cached_values::<u32>(), HashMap::from([(4, 40)]));
        assert_eq!(loader.loader().calls.lock().unwrap().len(), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_window_releases_keys_for_retry() {
        let started = AtomicBool::new(false);
        let loader = DataLoader::new(TestLoader::default(), move |task| {
            if started.swap(true, Ordering::Relaxed) {
                tokio::spawn(task);
            }
        });
        assert_eq!(loader.load_one(4).await, Err(LoadError::DispatchCancelled));
        assert_eq!(loader.load_one(4).await, Ok(Some(40)));
    }

    #[tokio::test(start_paused = true)]
    async fn aborted_batch_releases_all_waiters_without_cancelling_other_batches() {
        let handle = Arc::new(Mutex::new(None));
        let loader = DataLoader::new(TestLoader::default(), {
            let handle = handle.clone();
            move |task| {
                *handle.lock().unwrap() = Some(tokio::spawn(task).abort_handle());
            }
        });
        let first = loader.load_one(1);
        let second = loader.load_one(1);
        pin_mut!(first, second);
        assert!(poll!(&mut first).is_pending());
        assert!(poll!(&mut second).is_pending());
        loader.loader().started.notified().await;
        let abort = handle.lock().unwrap().take().unwrap();

        assert_eq!(loader.load_one(4).await, Ok(Some(40)));
        abort.abort();
        assert_eq!(first.await, Err(LoadError::DispatchCancelled));
        assert_eq!(second.await, Err(LoadError::DispatchCancelled));

        // The cancelled key can start a new dispatch.
        loader.loader().release.notify_one();
        assert_eq!(loader.load_one(1).await, Ok(Some(10)));
    }
}
