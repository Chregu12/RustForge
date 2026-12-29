#![cfg(feature = "redis-cluster")]

use rf_ratelimit::{attempt, RateLimitConfig, RateLimiter, RedisRateLimiter};
use std::{net::SocketAddr, sync::Arc};

fn fixture_url(address: &str) -> String {
    let fixture_auth = if std::env::var_os("RF_REDIS_CLUSTER_TEST_AUTH").is_some() {
        "default:fixture-only@"
    } else {
        ""
    };
    format!("redis://{fixture_auth}{address}")
}

#[tokio::test]
#[ignore = "requires RF_REDIS_CLUSTER_TEST_NODES with a disposable loopback Redis Cluster"]
async fn cluster_limit_is_atomic_across_clients_and_namespaces() {
    let nodes = std::env::var("RF_REDIS_CLUSTER_TEST_NODES").unwrap();
    let urls: Vec<_> = nodes
        .split(',')
        .map(|node| {
            let socket: SocketAddr = node.parse().unwrap();
            assert!(socket.ip().is_loopback());
            fixture_url(&socket.to_string())
        })
        .collect();
    let seeds: Vec<_> = urls.iter().map(String::as_str).collect();
    let config = RateLimitConfig::per_minute(5).with_prefix("reverb-limit:fixture");
    let primary = Arc::new(
        RedisRateLimiter::connect_cluster(&seeds, config.clone())
            .await
            .unwrap(),
    );
    let replica = Arc::new(
        RedisRateLimiter::connect_cluster(&seeds, config)
            .await
            .unwrap(),
    );
    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..30 {
        let limiter = if index % 2 == 0 {
            primary.clone()
        } else {
            replica.clone()
        };
        tasks.spawn(async move { limiter.check("target").await.unwrap() });
    }
    let mut accepted = 0;
    while let Some(result) = tasks.join_next().await {
        let result = result.unwrap();
        if result.allowed {
            accepted += 1;
            assert!(result.retry_after.is_none());
        } else {
            assert!(result.retry_after.is_some());
        }
    }
    assert_eq!(accepted, 5);
    assert_eq!(primary.info("target").await.unwrap().remaining, 0);
    assert_eq!(replica.info("another").await.unwrap().remaining, 5);
    primary.reset("target").await.unwrap();
    assert!(replica.check("target").await.unwrap().allowed);
    replica.reset("target").await.unwrap();

    let executed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut callbacks = tokio::task::JoinSet::new();
    for index in 0..30 {
        let limiter = if index % 2 == 0 {
            primary.clone()
        } else {
            replica.clone()
        };
        let executed = executed.clone();
        callbacks.spawn(async move {
            attempt(limiter.as_ref(), "callback", || async move {
                executed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                index
            })
            .await
            .unwrap()
        });
    }
    let mut outcomes = 0;
    while let Some(result) = callbacks.join_next().await {
        outcomes += usize::from(result.unwrap().is_some());
    }
    assert_eq!(outcomes, 5);
    assert_eq!(executed.load(std::sync::atomic::Ordering::Relaxed), 5);
    primary.reset("callback").await.unwrap();
}
