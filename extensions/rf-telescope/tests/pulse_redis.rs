#![cfg(feature = "redis-pulse")]

use redis::{
    aio::MultiplexedConnection,
    streams::{StreamPendingReply, StreamRangeReply, StreamReadReply},
};
use rf_telescope::pulse::{Measurement, Pulse, Recorder, RedisIngest, RedisIngestOptions};
use serde_json::Value;
use sqlx::{
    postgres::{PgConnectOptions, PgPoolOptions},
    AssertSqlSafe, PgPool,
};
use std::{future::pending, str::FromStr, time::Duration};
use tokio::time::{sleep, timeout};
use uuid::Uuid;

async fn stream_size(connection: &mut MultiplexedConnection, key: &str) -> usize {
    redis::cmd("XLEN")
        .arg(key)
        .query_async(connection)
        .await
        .unwrap()
}

async fn append(connection: &mut MultiplexedConnection, key: &str, event: impl redis::ToRedisArgs) {
    redis::cmd("XADD")
        .arg(key)
        .arg("*")
        .arg("event")
        .arg(event)
        .query_async::<String>(connection)
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "requires disposable local RF_PULSE_TEST_POSTGRES_URL and RF_PULSE_TEST_REDIS_URL"]
async fn redis_stream_preserves_pending_entries_and_recovers_without_double_counting() {
    let postgres = std::env::var("RF_PULSE_TEST_POSTGRES_URL").unwrap();
    let redis = std::env::var("RF_PULSE_TEST_REDIS_URL").unwrap();
    let label = Uuid::new_v4().simple().to_string();
    let namespace = format!("pulse_test_{label}");
    let admin = PgPool::connect(&postgres).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {namespace}")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .connect_with(
            PgConnectOptions::from_str(&postgres)
                .unwrap()
                .options([("search_path", &namespace)]),
        )
        .await
        .unwrap();

    let key = format!("rf_pulse:{namespace}:ingest");
    let lease = Duration::from_millis(40);
    let ingest = RedisIngest::connect(
        &redis,
        &namespace,
        RedisIngestOptions {
            batch_size: 2,
            capacity: 2,
            reclaim_after: lease,
            idle_poll: Duration::from_millis(20),
        },
    )
    .await
    .unwrap();
    let mut direct = redis::Client::open(rf_tls::redis::connection_info(&redis).unwrap())
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let sink = Pulse::connect(pool.clone(), "consumer")
        .await
        .unwrap()
        .with_retention_hours(1)
        .unwrap();
    let source = Pulse::connect(pool.clone(), "producer")
        .await
        .unwrap()
        .with_redis_ingest(ingest.clone());
    source
        .try_record(Recorder::Requests, "/orders/{id}", Measurement::default())
        .await
        .unwrap();
    let imported: StreamReadReply = redis::cmd("XREADGROUP")
        .arg(&["GROUP", "rf-pulse-v1", "vanished", "COUNT", "1", "STREAMS"])
        .arg(&key)
        .arg(">")
        .query_async(&mut direct)
        .await
        .unwrap();
    let original: Vec<u8> = imported.keys[0].ids[0].get("event").unwrap();
    source
        .try_record(
            Recorder::Requests,
            "/orders/{id}",
            Measurement {
                duration_ms: Some(1200.0),
                slow: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(source
        .try_record(Recorder::Requests, "/overflow", Measurement::default())
        .await
        .is_err());
    assert_eq!(stream_size(&mut direct, &key).await, 2);
    assert!(sink.snapshot(1).await.unwrap().groups.is_empty());

    sqlx::query(
        "ALTER TABLE rf_pulse_minutes ADD CONSTRAINT fixture_abort CHECK (label <> '/orders/{id}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sleep(lease).await;
    let mut worker = ingest.worker(sink.clone());
    assert!(worker.drain_once().await.is_err());
    let unacked: StreamPendingReply = redis::cmd("XPENDING")
        .arg(&key)
        .arg("rf-pulse-v1")
        .query_async(&mut direct)
        .await
        .unwrap();
    assert_eq!(unacked.count(), 2);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM rf_pulse_ingest_receipts")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    sqlx::query("ALTER TABLE rf_pulse_minutes DROP CONSTRAINT fixture_abort")
        .execute(&pool)
        .await
        .unwrap();
    drop(worker);
    sleep(lease).await;
    let mut worker = ingest.worker(sink.clone());
    assert_eq!(worker.drain_once().await.unwrap().committed, 2);
    assert_eq!(stream_size(&mut direct, &key).await, 0);
    let requests = &sink.snapshot(1).await.unwrap().groups["requests"];
    assert_eq!(requests.count, 2.0);
    assert_eq!(requests.total_duration_ms, 1200.0);

    append(&mut direct, &key, original.clone()).await;
    let mut expired: Value = serde_json::from_slice(&original).unwrap();
    expired["id"] = Value::String(Uuid::new_v4().to_string());
    expired["sample"]["bucket"] = Value::from(0);
    append(&mut direct, &key, expired.to_string()).await;
    let replay = ingest.worker(sink.clone()).drain_once().await.unwrap();
    assert_eq!(replay.duplicates, 1);
    assert_eq!(replay.expired, 1);
    assert_eq!(replay.committed, 0);
    append(&mut direct, &key, "unparseable").await;
    assert_eq!(worker.drain_once().await.unwrap().malformed, 1);
    assert_eq!(stream_size(&mut direct, &key).await, 0);
    assert_eq!(
        sink.snapshot(1).await.unwrap().groups["requests"].observed,
        2
    );

    let mut worker = ingest.worker(sink.clone());
    let task = tokio::spawn(async move {
        worker
            .run_until(pending(), |error| {
                panic!("unexpected ingest failure: {error:#}")
            })
            .await
            .unwrap();
    });
    source
        .try_record(Recorder::Jobs, "reports", Measurement::default())
        .await
        .unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if sink.snapshot(1).await.unwrap().groups.contains_key("jobs") {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    ingest.request_restart().await.unwrap();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap();

    let mut tombstone: Value = serde_json::from_slice(&original).unwrap();
    tombstone["id"] = Value::String(Uuid::new_v4().to_string());
    let old_bucket = tombstone["sample"]["bucket"].as_i64().unwrap() - 7200;
    tombstone["sample"]["bucket"] = Value::from(old_bucket);
    let relaxed_sink = Pulse::connect(pool.clone(), "stale-worker").await.unwrap();
    let mut old_worker = ingest.worker(relaxed_sink);
    append(&mut direct, &key, tombstone.to_string()).await;
    assert_eq!(old_worker.drain_once().await.unwrap().committed, 1);
    assert_eq!(sink.prune(1).await.unwrap(), 1);
    append(&mut direct, &key, tombstone.to_string()).await;
    let old_replay = old_worker.drain_once().await.unwrap();
    assert_eq!(old_replay.expired, 1);
    assert_eq!(old_replay.committed, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM rf_pulse_ingest_receipts WHERE bucket = $1"
        )
        .bind(old_bucket)
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    let leftovers: StreamRangeReply = redis::cmd("XRANGE")
        .arg(&key)
        .arg("-")
        .arg("+")
        .query_async(&mut direct)
        .await
        .unwrap();
    assert!(leftovers.ids.is_empty());
    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {namespace} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
}
