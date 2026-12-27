use std::{
    borrow::Cow,
    collections::{hash_map::RandomState, HashMap},
    hash::{BuildHasher, Hash},
    marker::PhantomData,
    num::NonZeroUsize,
};

/// Creates independent caches for the different key types on a loader.
pub trait CacheFactory: Send + Sync + 'static {
    fn create<K, V>(&self) -> Box<dyn CacheStorage<Key = K, Value = V>>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static;
}

/// Storage for a loader cache. Reads may update access order.
pub trait CacheStorage: Send + Sync + 'static {
    type Key: Clone + Eq + Hash + Send + Sync + 'static;
    type Value: Clone + Send + Sync + 'static;

    fn get(&mut self, key: &Self::Key) -> Option<&Self::Value>;
    fn insert(&mut self, key: Cow<'_, Self::Key>, value: Cow<'_, Self::Value>);
    fn remove(&mut self, key: &Self::Key);
    fn clear(&mut self);
    fn iter(&self) -> Box<dyn Iterator<Item = (&Self::Key, &Self::Value)> + '_>;
}

/// Batches requests without retaining results after a batch completes.
pub struct NoCache;

impl CacheFactory for NoCache {
    fn create<K, V>(&self) -> Box<dyn CacheStorage<Key = K, Value = V>>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        Box::new(EmptyStorage(PhantomData))
    }
}

struct EmptyStorage<K, V>(PhantomData<fn() -> (K, V)>);

impl<K, V> CacheStorage for EmptyStorage<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    type Key = K;
    type Value = V;

    fn get(&mut self, _: &K) -> Option<&V> {
        None
    }

    fn insert(&mut self, _: Cow<'_, K>, _: Cow<'_, V>) {}
    fn remove(&mut self, _: &K) {}
    fn clear(&mut self) {}

    fn iter(&self) -> Box<dyn Iterator<Item = (&K, &V)> + '_> {
        Box::new(std::iter::empty())
    }
}

/// An unbounded cache, normally scoped to one GraphQL request.
pub struct HashMapCache<S = RandomState>(PhantomData<S>);

impl<S: BuildHasher + Default + Send + Sync + 'static> HashMapCache<S> {
    /// Creates a cache using the specified hash builder.
    pub fn new() -> Self {
        Self(PhantomData)
    }
}

impl Default for HashMapCache {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: BuildHasher + Default + Send + Sync + 'static> CacheFactory for HashMapCache<S> {
    fn create<K, V>(&self) -> Box<dyn CacheStorage<Key = K, Value = V>>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        Box::new(HashMap::<K, V, S>::default())
    }
}

impl<K, V, S> CacheStorage for HashMap<K, V, S>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
    S: BuildHasher + Send + Sync + 'static,
{
    type Key = K;
    type Value = V;

    fn get(&mut self, key: &K) -> Option<&V> {
        HashMap::get(self, key)
    }

    fn insert(&mut self, key: Cow<'_, K>, value: Cow<'_, V>) {
        HashMap::insert(self, key.into_owned(), value.into_owned());
    }

    fn remove(&mut self, key: &K) {
        HashMap::remove(self, key);
    }

    fn clear(&mut self) {
        HashMap::clear(self);
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (&K, &V)> + '_> {
        Box::new(HashMap::iter(self))
    }
}

/// A bounded cache that evicts the least-recently used record.
pub struct LruCache(NonZeroUsize);

impl LruCache {
    /// Creates a cache with a nonzero capacity.
    pub fn new(capacity: usize) -> Self {
        Self(NonZeroUsize::new(capacity).expect("LRU cache capacity must be greater than zero"))
    }
}

impl CacheFactory for LruCache {
    fn create<K, V>(&self) -> Box<dyn CacheStorage<Key = K, Value = V>>
    where
        K: Clone + Eq + Hash + Send + Sync + 'static,
        V: Clone + Send + Sync + 'static,
    {
        Box::new(lru::LruCache::new(self.0))
    }
}

impl<K, V> CacheStorage for lru::LruCache<K, V>
where
    K: Clone + Eq + Hash + Send + Sync + 'static,
    V: Clone + Send + Sync + 'static,
{
    type Key = K;
    type Value = V;

    fn get(&mut self, key: &K) -> Option<&V> {
        lru::LruCache::get(self, key)
    }

    fn insert(&mut self, key: Cow<'_, K>, value: Cow<'_, V>) {
        self.put(key.into_owned(), value.into_owned());
    }

    fn remove(&mut self, key: &K) {
        self.pop(key);
    }

    fn clear(&mut self) {
        lru::LruCache::clear(self);
    }

    fn iter(&self) -> Box<dyn Iterator<Item = (&K, &V)> + '_> {
        Box::new(lru::LruCache::iter(self))
    }
}
