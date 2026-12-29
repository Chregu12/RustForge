//! Asynchronous batching and per-key-type caching for GraphQL resolvers.

mod cache;

pub use cache::{CacheFactory, CacheStorage, HashMapCache, LruCache, NoCache};

use futures::{channel::oneshot, future::BoxFuture};
use std::{
    any::{Any, TypeId},
    borrow::Cow,
    collections::{HashMap, HashSet},
    future::Future,
    hash::Hash,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

/// Loads values for one key type. Omit missing keys from the returned map.
///
/// A single loader may implement this trait for multiple key types.
pub trait Loader<K: Clone + Eq + Hash + Send + Sync + 'static>: Send + Sync + 'static {
    type Value: Clone + Send + Sync + 'static;
    type Error: Clone + Send + 'static;

    fn load(
        &self,
        keys: &[K],
    ) -> impl Future<Output = Result<HashMap<K, Self::Value>, Self::Error>> + Send;
}

/// Legacy application trait for explicit batch operations.
///
/// Implement [Loader] to register a loader with [DataLoader].
#[async_trait::async_trait]
pub trait BatchLoader<K, V>
where
    K: Send + Sync + Hash + Eq + Clone + 'static,
    V: Send + Sync + Clone + 'static,
{
    type Error: std::error::Error + Send + Sync + 'static;

    /// Batch load entities by their keys.
    async fn batch_load(&self, keys: &[K]) -> Result<HashMap<K, V>, Self::Error>;
}

type BatchResult<K, V, E> = Result<HashMap<K, V>, E>;

struct Request<K, V, E> {
    missing: HashSet<K>,
    cached: HashMap<K, V>,
    reply: oneshot::Sender<BatchResult<K, V, E>>,
}

struct Batch<K, V, E> {
    keys: HashSet<K>,
    requests: Vec<Request<K, V, E>>,
    ready: Option<oneshot::Sender<()>>,
}

struct KeyState<K, V, E> {
    cache: Box<dyn CacheStorage<Key = K, Value = V>>,
    cache_enabled: bool,
    pending: Option<Batch<K, V, E>>,
}

type LoaderState<K, T> = KeyState<K, <T as Loader<K>>::Value, <T as Loader<K>>::Error>;
type KeyStates = HashMap<TypeId, Box<dyn Any + Send>>;

struct Inner<T> {
    loader: T,
    states: Mutex<KeyStates>,
    cache_enabled: AtomicBool,
}

/// A loader that batches concurrent requests and optionally caches results.
pub struct DataLoader<T, C = NoCache> {
    inner: Arc<Inner<T>>,
    cache_factory: C,
    delay: Duration,
    max_batch_size: NonZeroUsize,
    spawn: Box<dyn Fn(BoxFuture<'static, ()>) + Send + Sync>,
}

impl<T> DataLoader<T> {
    /// Creates a loader that deduplicates within batches and retains no cache.
    pub fn new<S, R>(loader: T, spawner: S) -> Self
    where
        S: Fn(BoxFuture<'static, ()>) -> R + Send + Sync + 'static,
    {
        Self::with_cache(loader, spawner, NoCache)
    }
}

impl<T, C: CacheFactory> DataLoader<T, C> {
    /// Creates a loader with one cache per supported key type.
    pub fn with_cache<S, R>(loader: T, spawner: S, cache_factory: C) -> Self
    where
        S: Fn(BoxFuture<'static, ()>) -> R + Send + Sync + 'static,
    {
        Self {
            inner: Arc::new(Inner {
                loader,
                states: Mutex::new(HashMap::new()),
                cache_enabled: AtomicBool::new(true),
            }),
            cache_factory,
            delay: Duration::from_millis(1),
            max_batch_size: NonZeroUsize::new(1000).unwrap(),
            spawn: Box::new(move |future| {
                spawner(future);
            }),
        }
    }

    /// Sets how long a non-full batch can accumulate requests.
    #[must_use]
    pub fn delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Sets the maximum keys per backend call and the immediate dispatch threshold.
    #[must_use]
    pub fn max_batch_size(mut self, max_batch_size: usize) -> Self {
        self.max_batch_size = NonZeroUsize::new(max_batch_size)
            .expect("DataLoader batch size must be greater than zero");
        self
    }

    pub fn loader(&self) -> &T {
        &self.inner.loader
    }

    /// Enables or disables cache use without clearing stored values.
    pub fn enable_all_cache(&self, enable: bool) {
        self.inner.cache_enabled.store(enable, Ordering::Relaxed);
    }

    /// Enables or disables cache use for one key type.
    pub fn enable_cache<K>(&self, enable: bool)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        self.state_mut::<K>(&mut self.inner.states.lock().unwrap())
            .cache_enabled = enable;
    }

    /// Loads one key and returns None for a missing value.
    pub async fn load_one<K>(&self, key: K) -> Result<Option<T::Value>, T::Error>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        let mut values = self.load_many([key.clone()]).await?;
        Ok(values.remove(&key))
    }

    /// Loads each requested key once per batch and returns only requested values.
    pub async fn load_many<K, I>(&self, keys: I) -> Result<HashMap<K, T::Value>, T::Error>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        I: IntoIterator<Item = K>,
        T: Loader<K>,
    {
        let (receiver, timer, expedite) = {
            let mut states = self.inner.states.lock().unwrap();
            let state = self.state_mut::<K>(&mut states);
            let mut cached = HashMap::new();
            let mut missing = HashSet::new();
            let use_cache = state.cache_enabled && self.inner.cache_enabled.load(Ordering::Relaxed);

            for key in keys {
                let cached_value = if use_cache {
                    state.cache.get(&key)
                } else {
                    None
                };
                if let Some(value) = cached_value {
                    cached.insert(key, value.clone());
                } else {
                    missing.insert(key);
                }
            }
            if missing.is_empty() {
                return Ok(cached);
            }

            let mut timer = None;
            let batch = state.pending.get_or_insert_with(|| {
                let (ready, wake) = oneshot::channel();
                timer = Some(wake);
                Batch {
                    keys: HashSet::new(),
                    requests: Vec::new(),
                    ready: Some(ready),
                }
            });
            batch.keys.extend(missing.iter().cloned());
            let (reply, receiver) = oneshot::channel();
            batch.requests.push(Request {
                missing,
                cached,
                reply,
            });
            let expedite = if batch.keys.len() >= self.max_batch_size.get() {
                batch.ready.take()
            } else {
                None
            };
            (receiver, timer, expedite)
        };

        if let Some(expedite) = expedite {
            let _ = expedite.send(());
        }
        if let Some(timer) = timer {
            self.dispatch::<K>(timer);
        }

        receiver
            .await
            .expect("DataLoader batch task ended without a result")
    }

    /// Adds records to the cache. Has no effect when using [NoCache].
    pub async fn feed_many<K, I>(&self, values: I)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        I: IntoIterator<Item = (K, T::Value)>,
        T: Loader<K>,
    {
        let mut states = self.inner.states.lock().unwrap();
        let cache = &mut self.state_mut::<K>(&mut states).cache;
        for (key, value) in values {
            cache.insert(Cow::Owned(key), Cow::Owned(value));
        }
    }

    pub async fn feed_one<K>(&self, key: K, value: T::Value)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        self.feed_many([(key, value)]).await;
    }

    pub fn clear<K>(&self)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        self.state_mut::<K>(&mut self.inner.states.lock().unwrap())
            .cache
            .clear();
    }

    pub fn get_cached_values<K>(&self) -> HashMap<K, T::Value>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        let states = self.inner.states.lock().unwrap();
        states
            .get(&TypeId::of::<K>())
            .map_or_else(HashMap::new, |state| {
                state
                    .downcast_ref::<LoaderState<K, T>>()
                    .unwrap()
                    .cache
                    .iter()
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect()
            })
    }

    fn state_mut<'a, K>(&self, states: &'a mut KeyStates) -> &'a mut LoaderState<K, T>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        states
            .entry(TypeId::of::<K>())
            .or_insert_with(|| {
                Box::new(KeyState {
                    cache: self.cache_factory.create::<K, T::Value>(),
                    cache_enabled: true,
                    pending: None::<Batch<K, T::Value, T::Error>>,
                })
            })
            .downcast_mut()
            .unwrap()
    }

    fn dispatch<K>(&self, ready: oneshot::Receiver<()>)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        let inner = Arc::clone(&self.inner);
        let cancel_inner = Arc::clone(&inner);
        // If the spawner discards the task before dispatch, close its receivers and
        // let the next request start a batch of its own.
        let mut lease = PendingDispatch(Some(move || {
            let batch = cancel_inner
                .existing_state::<K>(&mut cancel_inner.states.lock().unwrap())
                .pending
                .take();
            drop(batch);
        }));
        let delay = self.delay;
        let max_batch_size = self.max_batch_size.get();
        (self.spawn)(Box::pin(async move {
            let timer = async_io::Timer::after(delay);
            futures::pin_mut!(timer, ready);
            let _ = futures::future::select(timer, ready).await;
            let batch = {
                let mut states = inner.states.lock().unwrap();
                let batch = inner.existing_state::<K>(&mut states).pending.take();
                lease.disarm();
                batch
            };
            if let Some(batch) = batch {
                inner.load_batch(batch, max_batch_size).await;
            }
        }));
    }
}

struct PendingDispatch<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> PendingDispatch<F> {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl<F: FnOnce()> Drop for PendingDispatch<F> {
    fn drop(&mut self) {
        if let Some(cancel) = self.0.take() {
            cancel();
        }
    }
}

impl<T> Inner<T> {
    fn existing_state<'a, K>(&self, states: &'a mut KeyStates) -> &'a mut LoaderState<K, T>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        states
            .get_mut(&TypeId::of::<K>())
            .unwrap()
            .downcast_mut()
            .unwrap()
    }

    async fn load_batch<K>(&self, batch: Batch<K, T::Value, T::Error>, max_batch_size: usize)
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        T: Loader<K>,
    {
        let keys: Vec<_> = batch.keys.into_iter().collect();
        let mut loaded = HashMap::new();
        let mut failures = HashMap::new();
        for chunk in keys.chunks(max_batch_size) {
            match self.loader.load(chunk).await {
                Ok(values) => loaded.extend(values),
                Err(error) => failures.extend(chunk.iter().map(|key| (key.clone(), error.clone()))),
            }
        }

        {
            let mut states = self.states.lock().unwrap();
            let state = self.existing_state::<K>(&mut states);
            if state.cache_enabled && self.cache_enabled.load(Ordering::Relaxed) {
                for (key, value) in &loaded {
                    state.cache.insert(Cow::Borrowed(key), Cow::Borrowed(value));
                }
            }
        }

        for Request {
            missing,
            mut cached,
            reply,
        } in batch.requests
        {
            let result = if let Some(error) = missing.iter().find_map(|key| failures.get(key)) {
                Err(error.clone())
            } else {
                cached.extend(missing.into_iter().filter_map(|key| {
                    let value = loaded.get(&key)?.clone();
                    Some((key, value))
                }));
                Ok(cached)
            };
            let _ = reply.send(result);
        }
    }
}

#[cfg(test)]
mod tests;
