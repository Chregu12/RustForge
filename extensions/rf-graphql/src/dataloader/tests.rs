use super::*;
use async_graphql::{value, Context, EmptyMutation, EmptySubscription, Object, Schema};
use futures::FutureExt;
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct CountingLoader {
    calls: Arc<Mutex<Vec<Vec<i32>>>>,
}

impl Loader<i32> for CountingLoader {
    type Value = String;
    type Error = &'static str;

    async fn load(&self, keys: &[i32]) -> BatchResult<i32, Self::Value, Self::Error> {
        self.calls.lock().unwrap().push(keys.to_vec());
        if keys.contains(&-1) {
            return Err("backend failed");
        }
        Ok(keys
            .iter()
            .filter(|&&key| key != 0)
            .map(|key| (*key, key.to_string()))
            .collect())
    }
}

impl Loader<String> for CountingLoader {
    type Value = String;
    type Error = &'static str;

    async fn load(&self, keys: &[String]) -> BatchResult<String, Self::Value, Self::Error> {
        Ok(keys
            .iter()
            .map(|key| (key.clone(), format!("loaded:{key}")))
            .collect())
    }
}

#[tokio::test]
async fn batches_graphql_resolvers_in_one_backend_call() {
    struct Query;

    #[Object]
    impl Query {
        async fn item(&self, ctx: &Context<'_>, id: i32) -> async_graphql::Result<Option<String>> {
            ctx.data::<crate::DataLoader<CountingLoader>>()?
                .load_one(id)
                .await
                .map_err(async_graphql::Error::new)
        }
    }

    let backend = CountingLoader::default();
    let calls = Arc::clone(&backend.calls);
    let loader = DataLoader::new(backend, tokio::spawn)
        .delay(Duration::from_secs(15))
        .max_batch_size(2);
    let schema = Schema::build(Query, EmptyMutation, EmptySubscription)
        .data(loader)
        .finish();
    let response = tokio::time::timeout(
        Duration::from_secs(2),
        schema.execute("{ first: item(id: 1), duplicate: item(id: 1), second: item(id: 2) }"),
    )
    .await
    .expect("a full batch should dispatch immediately");
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    assert_eq!(
        response.data,
        value!({ "first": "1", "duplicate": "1", "second": "2" })
    );

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].len(), 2);
    assert_eq!(
        calls[0].iter().copied().collect::<HashSet<_>>(),
        HashSet::from([1, 2])
    );
}

#[tokio::test]
async fn deduplicates_concurrent_keys_without_caching_them() {
    let loader = DataLoader::new(CountingLoader::default(), tokio::spawn);
    let (first, duplicate, second, missing) = tokio::join!(
        loader.load_one(1),
        loader.load_one(1),
        loader.load_one(2),
        loader.load_one(0)
    );
    assert_eq!(first.unwrap().as_deref(), Some("1"));
    assert_eq!(duplicate.unwrap().as_deref(), Some("1"));
    assert_eq!(second.unwrap().as_deref(), Some("2"));
    assert_eq!(missing.unwrap(), None);
    {
        let calls = loader.loader().calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].iter().copied().collect::<HashSet<_>>(),
            HashSet::from([0, 1, 2])
        );
        assert_eq!(calls[0].len(), 3);
    }

    assert!(loader.get_cached_values::<i32>().is_empty());
    assert_eq!(loader.load_one(1).await.unwrap().as_deref(), Some("1"));
    assert_eq!(loader.loader().calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn enforces_the_backend_batch_limit_and_ignores_an_empty_request() {
    let loader = DataLoader::new(CountingLoader::default(), tokio::spawn)
        .delay(Duration::from_secs(15))
        .max_batch_size(3);
    assert!(loader
        .load_many(std::iter::empty::<i32>())
        .await
        .unwrap()
        .is_empty());
    assert!(loader.loader().calls.lock().unwrap().is_empty());

    let response = tokio::time::timeout(Duration::from_secs(2), loader.load_many(1..8))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.len(), 7);
    let calls = loader.loader().calls.lock().unwrap();
    assert_eq!(calls.iter().map(Vec::len).collect::<Vec<_>>(), [3, 3, 1]);
    assert_eq!(
        calls.iter().flatten().copied().collect::<HashSet<_>>(),
        (1..8).collect()
    );
}

#[tokio::test]
async fn propagates_an_error_to_all_waiters_for_the_failed_batch() {
    let loader = DataLoader::with_cache(
        CountingLoader::default(),
        tokio::spawn,
        HashMapCache::default(),
    );
    let (failure, batched) = tokio::join!(loader.load_one(-1), loader.load_one(2));
    assert_eq!(failure.unwrap_err(), "backend failed");
    assert_eq!(batched.unwrap_err(), "backend failed");
    assert!(loader.get_cached_values::<i32>().is_empty());
    assert_eq!(loader.loader().calls.lock().unwrap().len(), 1);

    assert_eq!(loader.load_one(2).await.unwrap().as_deref(), Some("2"));
}

#[tokio::test]
async fn retains_positive_cache_entries_and_keeps_key_types_independent() {
    let loader = DataLoader::with_cache(
        CountingLoader::default(),
        tokio::spawn,
        HashMapCache::default(),
    );

    loader
        .feed_many([(1, "primed".to_owned()), (2, "seed".to_owned())])
        .await;
    loader
        .feed_one("1".to_owned(), "string cache".to_owned())
        .await;
    assert_eq!(loader.load_one(1).await.unwrap().as_deref(), Some("primed"));
    assert_eq!(
        loader.load_one("1".to_owned()).await.unwrap().as_deref(),
        Some("string cache")
    );
    assert!(loader.loader().calls.lock().unwrap().is_empty());

    // Missing rows are not cached, as in the upstream API.
    let partial = loader.load_many([0, 2, 3]).await.unwrap();
    assert_eq!(partial.get(&2).map(String::as_str), Some("seed"));
    assert_eq!(partial.get(&3).map(String::as_str), Some("3"));
    assert!(!partial.contains_key(&0));
    assert!(!loader.get_cached_values::<i32>().contains_key(&0));
    assert_eq!(loader.load_one(3).await.unwrap().as_deref(), Some("3"));
    assert_eq!(loader.loader().calls.lock().unwrap().len(), 1);

    loader.enable_cache::<i32>(false);
    assert_eq!(loader.load_one(1).await.unwrap().as_deref(), Some("1"));
    assert_eq!(loader.get_cached_values::<i32>()[&1], "primed");
    assert_eq!(
        loader.load_one("1".to_owned()).await.unwrap().as_deref(),
        Some("string cache")
    );

    loader.enable_all_cache(false);
    assert_eq!(
        loader.load_one("1".to_owned()).await.unwrap().as_deref(),
        Some("loaded:1")
    );
    loader.enable_all_cache(true);
    loader.enable_cache::<i32>(true);
    loader.clear::<i32>();
    assert!(loader.get_cached_values::<i32>().is_empty());
    assert_eq!(loader.get_cached_values::<String>()["1"], "string cache");
}

#[tokio::test]
async fn supports_lru_eviction_and_access_order() {
    let loader = DataLoader::with_cache(CountingLoader::default(), tokio::spawn, LruCache::new(2));
    loader
        .feed_many([(1, "one".to_owned()), (2, "two".to_owned())])
        .await;
    assert_eq!(loader.load_one(1).await.unwrap().as_deref(), Some("one"));
    loader.feed_one(3, "three".to_owned()).await;
    assert_eq!(
        loader
            .get_cached_values::<i32>()
            .keys()
            .copied()
            .collect::<HashSet<_>>(),
        HashSet::from([1, 3])
    );
    assert!(loader.loader().calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn dropping_one_caller_does_not_cancel_the_shared_load() {
    let loader = DataLoader::new(CountingLoader::default(), tokio::spawn)
        .delay(Duration::from_secs(15))
        .max_batch_size(2);
    let mut dropped = Box::pin(loader.load_one(1));
    assert!(futures::poll!(&mut dropped).is_pending());
    drop(dropped);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), loader.load_one(2))
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("2")
    );
    assert_eq!(loader.loader().calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_dropped_dispatch_does_not_leave_future_requests_waiting() {
    let dispatches = AtomicUsize::new(0);
    let loader = DataLoader::new(CountingLoader::default(), move |task| {
        if dispatches.fetch_add(1, Ordering::Relaxed) > 0 {
            tokio::spawn(task);
        }
    });

    let cancelled = std::panic::AssertUnwindSafe(loader.load_one(1))
        .catch_unwind()
        .await;
    assert!(cancelled.is_err());
    assert_eq!(loader.load_one(2).await.unwrap().as_deref(), Some("2"));
}

#[test]
fn works_with_a_non_tokio_spawner() {
    let loader = DataLoader::new(CountingLoader::default(), |task| {
        std::thread::spawn(|| futures::executor::block_on(task))
    });
    assert_eq!(
        futures::executor::block_on(loader.load_one(1))
            .unwrap()
            .as_deref(),
        Some("1")
    );
}
