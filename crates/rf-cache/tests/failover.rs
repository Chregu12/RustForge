use rf_cache::{Cache, FailoverCache, MemoryCache};
use std::{num::NonZeroUsize, time::Duration};

#[tokio::test]
async fn memory_cache_evicts_least_recent_value_and_its_tags() {
    let cache = MemoryCache::with_capacity(NonZeroUsize::new(2).unwrap());
    let ttl = Duration::from_secs(30);
    cache.set("active", &"keep", ttl).await.unwrap();
    cache
        .tags(&["evicted"])
        .set("middle", &"drop", ttl)
        .await
        .unwrap();
    assert_eq!(
        cache.get::<String>("active").await.unwrap().as_deref(),
        Some("keep")
    );
    cache.set("new", &"new", ttl).await.unwrap();
    assert_eq!(cache.get::<String>("middle").await.unwrap(), None);
    assert!(cache.exists("active").await.unwrap());
    cache.set("middle", &"new association", ttl).await.unwrap();
    cache.tags(&["evicted"]).flush().await.unwrap();
    assert_eq!(
        cache.get::<String>("middle").await.unwrap().as_deref(),
        Some("new association")
    );
}

#[tokio::test]
async fn failover_does_not_read_stale_fallback_copies_on_a_primary_miss() {
    let primary = MemoryCache::new();
    let fallback = MemoryCache::new();
    fallback
        .set("key", &"old", Duration::from_secs(30))
        .await
        .unwrap();
    let cache = FailoverCache::new(
        ("primary", primary),
        ("fallback", fallback),
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(cache.get::<String>("key").await.unwrap(), None);
    assert!(cache.subscribe().try_recv().is_err());
}

#[cfg(feature = "redis-backend")]
#[tokio::test]
#[ignore = "requires RF_CACHE_FAILOVER_TEST_ADDR pointing at an isolated loopback Redis instance"]
async fn cache_recovers_from_a_live_redis_pause_and_observes_eviction() {
    use rf_cache::RedisCache;
    use std::net::SocketAddr;

    let address: SocketAddr = std::env::var("RF_CACHE_FAILOVER_TEST_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let url = format!("redis://{address}");
    let primary = RedisCache::new(&url, "rf-cache-failover-live")
        .await
        .unwrap();
    let fallback = MemoryCache::with_capacity(NonZeroUsize::new(2).unwrap());
    let cache = FailoverCache::new(
        ("redis", primary.clone()),
        ("memory", fallback.clone()),
        Duration::from_millis(100),
    )
    .unwrap();
    let mut events = cache.subscribe();
    let mut control = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let _: () = redis::cmd("CLIENT")
        .arg("PAUSE")
        .arg(500)
        .arg("ALL")
        .query_async(&mut control)
        .await
        .unwrap();
    cache
        .set("during-pause", &"fallback", Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        fallback
            .get::<String>("during-pause")
            .await
            .unwrap()
            .as_deref(),
        Some("fallback")
    );
    let event = events.recv().await.unwrap();
    assert_eq!(event.operation, "set");
    assert_eq!(&*event.primary, "redis");
    assert!(event.timed_out);

    tokio::time::sleep(Duration::from_millis(600)).await;
    cache
        .set("after-pause", &"healthy", Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        primary
            .get::<String>("after-pause")
            .await
            .unwrap()
            .as_deref(),
        Some("healthy")
    );
    assert!(events.try_recv().is_err());

    let memory: String = redis::cmd("INFO")
        .arg("memory")
        .query_async(&mut control)
        .await
        .unwrap();
    let used: usize = memory
        .lines()
        .find_map(|line| line.strip_prefix("used_memory:"))
        .unwrap()
        .parse()
        .unwrap();
    let _: () = redis::cmd("CONFIG")
        .arg("SET")
        .arg("maxmemory-policy")
        .arg("allkeys-lru")
        .query_async(&mut control)
        .await
        .unwrap();
    let _: () = redis::cmd("CONFIG")
        .arg("SET")
        .arg("maxmemory")
        .arg(used + 512 * 1024)
        .query_async(&mut control)
        .await
        .unwrap();
    let payload = "x".repeat(96 * 1024);
    for value in 0..25 {
        primary
            .set(
                &format!("eviction:{value}"),
                &payload,
                Duration::from_secs(300),
            )
            .await
            .unwrap();
    }
    let stats: String = redis::cmd("INFO")
        .arg("stats")
        .query_async(&mut control)
        .await
        .unwrap();
    let evictions: u64 = stats
        .lines()
        .find_map(|line| line.strip_prefix("evicted_keys:"))
        .unwrap()
        .parse()
        .unwrap();
    assert!(evictions > 0);
    let misses = futures::future::join_all((0..25).map(|index| {
        let cache = primary.clone();
        async move { !cache.exists(&format!("eviction:{index}")).await.unwrap() }
    }))
    .await;
    assert!(misses.iter().any(|miss| *miss));
}
