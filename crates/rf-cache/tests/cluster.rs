#![cfg(feature = "redis-cluster")]

use redis::aio::MultiplexedConnection;
use rf_cache::{Cache, RedisCache};
use std::{net::SocketAddr, time::Duration};
use tokio::time::{sleep, timeout};

fn fixture_url(address: &str) -> String {
    let fixture_auth = if std::env::var_os("RF_REDIS_CLUSTER_TEST_AUTH").is_some() {
        "default:fixture-only@"
    } else {
        ""
    };
    format!("redis://{fixture_auth}{address}")
}

async fn connect(address: String) -> MultiplexedConnection {
    let socket: SocketAddr = address.parse().unwrap();
    assert!(socket.ip().is_loopback());
    redis::Client::open(fixture_url(&address))
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap()
}

fn owner(nodes: &str, slot: u16) -> (&str, &str) {
    for line in nodes.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields[8..].iter().any(|owned| match owned.split_once('-') {
            Some((from, to)) => from
                .parse::<u16>()
                .ok()
                .zip(to.parse::<u16>().ok())
                .is_some_and(|(from, to)| (from..=to).contains(&slot)),
            None => owned.parse::<u16>().ok() == Some(slot),
        }) {
            return (fields[0], fields[1].split('@').next().unwrap());
        }
    }
    panic!("Cluster did not return an owner for slot {slot}");
}

#[tokio::test]
#[ignore = "requires RF_REDIS_CLUSTER_TEST_NODES with a disposable 3-primary 3-replica loopback cluster"]
async fn primary_only_reads_and_primary_promotion_preserve_the_cluster_cache() {
    let nodes = std::env::var("RF_REDIS_CLUSTER_TEST_NODES").unwrap();
    let addresses: Vec<_> = nodes.split(',').map(str::to_owned).collect();
    assert!(addresses.len() >= 3);
    for address in &addresses {
        assert!(address.parse::<SocketAddr>().unwrap().ip().is_loopback());
    }

    let urls: Vec<_> = addresses
        .iter()
        .map(|address| fixture_url(address))
        .collect();
    let seeds: Vec<_> = urls.iter().map(String::as_str).collect();
    let cache = RedisCache::connect_cluster(&seeds, "cluster-fixture")
        .await
        .unwrap();
    let other = RedisCache::connect_cluster(&seeds, "foreign-fixture")
        .await
        .unwrap();
    let ttl = Duration::from_secs(300);
    let key = "rf-cache:{636c75737465722d66697874757265}:cache:entry";
    let mut seed = connect(addresses[0].clone()).await;
    let slot: u16 = redis::cmd("CLUSTER")
        .arg("KEYSLOT")
        .arg(key)
        .query_async(&mut seed)
        .await
        .unwrap();
    let topology: String = redis::cmd("CLUSTER")
        .arg("NODES")
        .query_async(&mut seed)
        .await
        .unwrap();
    let (primary_id, primary_address) = owner(&topology, slot);
    let (replica_id, replica_address) = topology
        .lines()
        .find_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            (fields[3] == primary_id).then(|| (fields[0], fields[1].split('@').next().unwrap()))
        })
        .expect("A replica is assigned to the primary");
    let mut replica = connect(replica_address.to_owned()).await;
    let mut primary = connect(primary_address.to_owned()).await;
    let _: () = redis::cmd("READONLY")
        .query_async(&mut replica)
        .await
        .unwrap();
    cache.set("entry", &"first", ttl).await.unwrap();
    other.set("entry", &"other", ttl).await.unwrap();
    assert_eq!(
        cache.get::<String>("entry").await.unwrap().as_deref(),
        Some("first")
    );

    async fn wait_for_value(connection: &mut MultiplexedConnection, key: &str, value: &str) {
        timeout(Duration::from_secs(10), async {
            loop {
                let read: Option<String> = redis::cmd("GET")
                    .arg(key)
                    .query_async(connection)
                    .await
                    .unwrap();
                if read.as_deref() == Some(value) {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("replica applies the expected write");
    }
    wait_for_value(&mut replica, key, "\"first\"").await;

    // Pause only this replica's replication link by making upstream auth
    // deliberately invalid. The cluster remains writable on its primary.
    let auth: std::collections::HashMap<String, String> = redis::cmd("CONFIG")
        .arg("GET")
        .arg("masterauth")
        .query_async(&mut replica)
        .await
        .unwrap();
    let _: () = redis::cmd("CONFIG")
        .arg("SET")
        .arg("masterauth")
        .arg("discarded-test-credential")
        .query_async(&mut replica)
        .await
        .unwrap();
    let killed: usize = redis::cmd("CLIENT")
        .arg("KILL")
        .arg("TYPE")
        .arg("MASTER")
        .query_async(&mut replica)
        .await
        .unwrap();
    assert_eq!(killed, 1);
    cache.set("entry", &"before-promotion", ttl).await.unwrap();
    let stale: String = redis::cmd("GET")
        .arg(key)
        .query_async(&mut replica)
        .await
        .unwrap();
    assert_eq!(stale, "\"first\"");
    assert_eq!(
        cache.get::<String>("entry").await.unwrap().as_deref(),
        Some("before-promotion")
    );
    let _: () = redis::cmd("CONFIG")
        .arg("SET")
        .arg("masterauth")
        .arg(
            auth.get("masterauth")
                .map(String::as_str)
                .unwrap_or_default(),
        )
        .query_async(&mut replica)
        .await
        .unwrap();
    wait_for_value(&mut replica, key, "\"before-promotion\"").await;

    let _: () = redis::cmd("CLUSTER")
        .arg("FAILOVER")
        .query_async(&mut replica)
        .await
        .unwrap();
    timeout(Duration::from_secs(15), async {
        loop {
            let topology: String = redis::cmd("CLUSTER")
                .arg("NODES")
                .query_async(&mut primary)
                .await
                .unwrap();
            if owner(&topology, slot).0 == replica_id {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("replica is promoted");
    assert_eq!(
        cache.get::<String>("entry").await.unwrap().as_deref(),
        Some("before-promotion")
    );
    cache.set("counter", &0, ttl).await.unwrap();
    let increments =
        futures::future::join_all((0..20).map(|_| cache.increment("counter", 1))).await;
    assert!(increments.iter().all(Result::is_ok));
    assert_eq!(cache.get::<i64>("counter").await.unwrap(), Some(20));
    assert_eq!(
        cache.increment("new-counter", i64::MAX).await.unwrap(),
        i64::MAX
    );
    let remaining: i64 = redis::cmd("PTTL")
        .arg("rf-cache:{636c75737465722d66697874757265}:cache:new-counter")
        .query_async(&mut replica)
        .await
        .unwrap();
    assert!((86_390_000..=86_400_000).contains(&remaining));

    cache.flush().await.unwrap();
    assert!(!cache.exists("entry").await.unwrap());
    assert_eq!(
        other.get::<String>("entry").await.unwrap().as_deref(),
        Some("other")
    );
}
