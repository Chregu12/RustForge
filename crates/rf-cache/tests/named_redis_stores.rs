#![cfg(feature = "redis-backend")]

use rf_cache::{Cache as AsyncCache, CacheError, CacheFacade as Cache, CacheStore, RedisCache};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

fn url() -> String {
    std::env::var("RF_CACHE_TEST_REDIS_URL")
        .expect("set RF_CACHE_TEST_REDIS_URL to a disposable Redis")
}

fn unique() -> String {
    format!("rf-test-{:032x}", rand::random::<u128>())
}

fn register(name: &str, url: &str, namespace: &str) -> CacheStore {
    Cache::register_redis_store(name, url, namespace).unwrap();
    Cache::store(name).unwrap()
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    serial: u128,
    statuses: Vec<String>,
}

#[tokio::test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
async fn named_redis_stores_exchange_typed_values_and_scope_flush() {
    let url = url();
    let name = unique();
    // These glob metacharacters must be literal when flushing the store.
    let namespace = format!("{name}*?[ns]\\");
    let first = register(&name, &url, &namespace);
    let second = register(&format!("{name}-other"), &url, &namespace);
    let direct = RedisCache::new(&url, first.redis_prefix()).await.unwrap();
    let unrelated_prefix = format!("{}-other-owner", first.redis_prefix());
    let unrelated = RedisCache::new(&url, &unrelated_prefix).await.unwrap();
    let ttl = Duration::from_secs(10);

    let value = Entry {
        serial: u128::MAX,
        statuses: vec!["ready".into(), "active".into()],
    };
    first.put("entry", &value, ttl).unwrap();
    assert_eq!(direct.get::<Entry>("entry").await.unwrap(), Some(value));
    assert!(second.get::<Entry>("entry").unwrap().is_none());

    direct.set("entry", &41_i64, ttl).await.unwrap();
    assert_eq!(first.get::<i64>("entry").unwrap(), Some(41));
    second.put("entry", 42_i64, ttl).unwrap();
    unrelated.set("entry", &43_i64, ttl).await.unwrap();
    Cache::put(&name, 44_i64, ttl).unwrap();

    first.flush().unwrap();
    assert!(!direct.exists("entry").await.unwrap());
    assert_eq!(second.get::<i64>("entry").unwrap(), Some(42));
    assert_eq!(unrelated.get::<i64>("entry").await.unwrap(), Some(43));
    assert_eq!(Cache::get::<i64>(&name).unwrap(), Some(44));
    assert!(Cache::register_redis_store(&name, &url, "different").is_err());
    assert_eq!(
        Cache::store(&name).unwrap().redis_prefix(),
        first.redis_prefix()
    );

    second.forget("entry").unwrap();
    unrelated.delete("entry").await.unwrap();
    Cache::forget(&name).unwrap();
}

#[test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
fn named_redis_store_ttl_and_touch_use_real_redis_expiry() {
    let name = unique();
    let store = register(&name, &url(), &name);

    assert!(!store.touch("missing", 10).unwrap());
    store
        .put("short", "drop", Duration::from_millis(120))
        .unwrap();
    store
        .put("extended", "keep", Duration::from_millis(230))
        .unwrap();
    assert!(store.touch("extended", Duration::from_secs(5)).unwrap());
    thread::sleep(Duration::from_millis(350));

    assert_eq!(store.get::<String>("short").unwrap(), None);
    assert_eq!(
        store.get::<String>("extended").unwrap().as_deref(),
        Some("keep")
    );
    assert!(!store.touch("short", 10).unwrap());
    assert!(store.touch("extended", 0).unwrap());
    assert!(!store.has("extended").unwrap());
}

#[tokio::test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
async fn named_redis_store_errors_are_redacted_and_never_fall_back() {
    let name = unique();
    let url = url();
    let missing = Cache::store(&name).err().unwrap().to_string();
    assert!(missing.contains("Unknown cache store"));
    assert!(!missing.contains(&name));

    let secret = "fake-redis-credential-value";
    let invalid_url = format!("redis://user:{secret}@127.0.0.1:bad-port");
    let error = Cache::register_redis_store(&name, &invalid_url, "errors")
        .unwrap_err()
        .to_string();
    assert!(!error.contains(secret));
    assert!(!error.contains(&invalid_url));
    assert!(Cache::store(&name).is_err());

    let store = register(&name, &url, "errors");
    let client = redis::Client::open(url).unwrap();
    let mut conn = client.get_multiplexed_async_connection().await.unwrap();
    let redis_key = format!("{}:cache:{name}", store.redis_prefix());
    let _: usize = redis::cmd("LPUSH")
        .arg(&redis_key)
        .arg(secret)
        .query_async(&mut conn)
        .await
        .unwrap();
    Cache::put(&name, 25, 10).unwrap();

    let error = store.get::<i64>(&name).unwrap_err();
    assert!(matches!(error, CacheError::Backend(_)));
    let error = error.to_string();
    assert!(!error.contains(secret));
    assert!(!error.contains(&redis_key));
    assert!(!error.contains("WRONGTYPE"));
    assert_eq!(Cache::get::<i64>(&name).unwrap(), Some(25));

    store.put(&name, secret, 10).unwrap();
    let error = store.get::<i64>(&name).unwrap_err();
    assert!(matches!(error, CacheError::Deserialization(_)));
    assert!(!error.to_string().contains(secret));
    store.forget(&name).unwrap();
    Cache::forget(&name).unwrap();
}

#[test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
fn named_redis_store_add_and_pull_are_atomic_under_contention() {
    fn concurrent<T: Send, F: Fn(u32) -> T + Sync>(action: F) -> Vec<T> {
        let barrier = Arc::new(Barrier::new(8));
        thread::scope(|scope| {
            (0..8)
                .map(|index| {
                    let barrier = Arc::clone(&barrier);
                    let action = &action;
                    scope.spawn(move || {
                        barrier.wait();
                        action(index)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|job| job.join().unwrap())
                .collect()
        })
    }

    let name = unique();
    let store = register(&name, &url(), &name);
    assert!(!store.add("no-ttl", 0, 0).unwrap());
    assert!(!store.has("no-ttl").unwrap());

    let added = concurrent(|index| store.add("contested", index, 10).unwrap().then_some(index));
    let winners = added.into_iter().flatten().collect::<Vec<_>>();
    assert_eq!(winners.len(), 1);
    assert_eq!(store.get::<u32>("contested").unwrap(), Some(winners[0]));

    let results = concurrent(|_| store.pull::<u32>("contested").unwrap());
    assert_eq!(results.into_iter().flatten().collect::<Vec<_>>(), winners);
    assert!(!store.has("contested").unwrap());
}

#[tokio::test]
#[ignore = "requires RF_CACHE_TEST_REDIS_URL"]
async fn named_redis_memo_isolated_and_invalidated() {
    use rf_cache::with_memo_scope;

    let name = unique();
    let url = url();
    let first = register(&name, &url, "memo-fixture");
    let second = register(&format!("{name}-second"), &url, "memo-fixture");
    let key = name.as_str();
    Cache::put(key, 100i64, 60).unwrap();
    second.put(key, 200i64, 60).unwrap();

    with_memo_scope(async {
        let one = first.memo().unwrap();
        let two = second.memo_async().unwrap();
        assert!(!one.has(key).unwrap());
        assert_eq!(two.get::<i64>(key).await.unwrap(), Some(200));
        assert_eq!(Cache::memo().unwrap().get::<i64>(key).unwrap(), Some(100));
        first.put(key, 5i64, 60).unwrap();
        let same = Cache::store(&name).unwrap().memo_async().unwrap();
        assert_eq!(same.get::<i64>(key).await.unwrap(), None);
        assert_eq!(same.increment(key, 3).await.unwrap(), 8);
        assert_eq!(one.get::<i64>(key).unwrap(), Some(8));
        assert_eq!(one.pull::<i64>(key).unwrap(), Some(8));
        assert!(!same.exists(key).await.unwrap());

        let direct = RedisCache::new(&url, first.redis_prefix()).await.unwrap();
        direct
            .set("large", &u128::MAX, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(same.get::<u128>("large").await.unwrap(), Some(u128::MAX));
        assert_eq!(one.get::<u128>("large").unwrap(), Some(u128::MAX));
        assert!(!one.add("large", 3u8, 60).unwrap());
        direct
            .set("large", &21u128, Duration::from_secs(60))
            .await
            .unwrap();
        assert_eq!(same.get::<u128>("large").await.unwrap(), Some(21));
        one.flush().unwrap();
        assert_eq!(same.get::<u128>("large").await.unwrap(), None);
        assert_eq!(two.get::<i64>(key).await.unwrap(), Some(200));
    })
    .await;
    with_memo_scope(async {
        assert_eq!(first.memo().unwrap().get::<i64>(key).unwrap(), None);
        assert_eq!(second.memo().unwrap().get::<i64>(key).unwrap(), Some(200));
    })
    .await;
    second.forget(key).unwrap();
    Cache::forget(key).unwrap();
}
