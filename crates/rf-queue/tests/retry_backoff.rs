use async_trait::async_trait;
use rf_queue::{Job, JobMetadata, MemoryQueue, Queue, QueueError, WorkOutcome, Worker};
use serde::{Deserialize, Serialize};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

#[derive(Serialize, Deserialize)]
struct RetryJob {
    delays: Vec<u64>,
}

#[async_trait]
impl Job for RetryJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "backoff-fixture"
    }

    fn backoff(&self) -> Vec<u64> {
        self.delays.clone()
    }

    fn max_retries(&self) -> u32 {
        5
    }
}

async fn prove_worker_delays(queue: Arc<dyn Queue>) {
    let mut metadata = JobMetadata::new(&RetryJob { delays: vec![1, 2] }).unwrap();
    let trace_id = uuid::Uuid::new_v4();
    metadata.trace_id = Some(trace_id);
    queue.push(metadata).await.unwrap();
    let attempts = Arc::new(Mutex::new(Vec::new()));
    let worker = Worker::new(queue.clone()).handle::<RetryJob>({
        let attempts = Arc::clone(&attempts);
        move |job| {
            let attempts = Arc::clone(&attempts);
            Box::pin(async move {
                assert_eq!(job.delays, [1, 2]);
                assert_eq!(rf_core::current_trace_id(), Some(trace_id));
                let mut times = attempts.lock().unwrap();
                times.push(Instant::now());
                if times.len() < 4 {
                    Err(QueueError::JobFailed("transient fixture".into()))
                } else {
                    Ok(())
                }
            })
        }
    });
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried),
    );
    for expected in [
        WorkOutcome::Retried,
        WorkOutcome::Retried,
        WorkOutcome::Completed,
    ] {
        let result = timeout(Duration::from_secs(12), async {
            loop {
                if let Some(outcome) = worker.work_once_outcome().await.unwrap() {
                    break outcome;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(result, expected);
    }
    let times = attempts.lock().unwrap();
    assert_eq!(times.len(), 4);
    for (pair, seconds) in times.windows(2).zip([1, 2, 2]) {
        assert!(pair[1].duration_since(pair[0]) >= Duration::from_secs(seconds));
    }
}

#[tokio::test]
async fn memory_worker_uses_configured_retry_sequence_without_early_delivery() {
    prove_worker_delays(Arc::new(MemoryQueue::new())).await;
}

#[tokio::test]
async fn invalid_backoff_does_not_drop_a_memory_reservation() {
    assert!(matches!(
        JobMetadata::new(&RetryJob {
            delays: vec![u64::MAX]
        }),
        Err(QueueError::ConfigError(_)),
    ));

    let queue = MemoryQueue::new();
    let job = JobMetadata::new(&RetryJob { delays: vec![] }).unwrap();
    let payload = serde_json::to_value(&job).unwrap();
    assert!(payload.get("backoff_secs").is_none());
    assert_eq!(
        serde_json::from_value::<JobMetadata>(payload)
            .unwrap()
            .retry_backoff(1),
        None
    );
    queue.push(job).await.unwrap();
    let mut reserved = queue.reserve("default").await.unwrap().unwrap();
    reserved.backoff_secs = vec![1, u64::MAX];
    assert!(matches!(
        queue.retry(reserved.clone()).await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(queue.reserve("default").await.unwrap().is_none());
    queue.fail(&reserved.id, "operator action").await.unwrap();
    assert_eq!(queue.failed().await.unwrap()[0].id, reserved.id);
}

#[cfg(feature = "redis-backend")]
async fn redis_queue(leases: bool) -> Arc<dyn Queue> {
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("private Redis fixture required");
    let prefix = format!("backoff-{}", uuid::Uuid::new_v4());
    let queue = rf_queue::RedisQueue::new(&url, &prefix).await.unwrap();
    if leases {
        Arc::new(
            queue
                .with_reservation_timeout(Duration::from_secs(5))
                .unwrap(),
        )
    } else {
        Arc::new(queue)
    }
}

#[cfg(feature = "redis-backend")]
#[tokio::test]
#[ignore = "requires RF_QUEUE_TEST_REDIS_URL"]
async fn redis_workers_respect_backoff_with_legacy_and_lease_reservations() {
    tokio::join!(
        async { prove_worker_delays(redis_queue(false).await).await },
        async { prove_worker_delays(redis_queue(true).await).await },
    );
}

#[cfg(feature = "database")]
mod database {
    use super::*;
    use rf_queue::drivers::database::{
        get_migration_sql, get_reservation_migration_sql, DatabaseQueue,
    };
    use sea_orm::{ConnectionTrait, Database};

    #[tokio::test]
    async fn sqlite_workers_respect_backoff_with_legacy_and_lease_reservations() {
        async fn instance(leases: bool) -> Arc<dyn Queue> {
            let db = Database::connect("sqlite::memory:").await.unwrap();
            db.execute_unprepared(get_migration_sql("sqlite"))
                .await
                .unwrap();
            if leases {
                db.execute_unprepared(get_reservation_migration_sql())
                    .await
                    .unwrap();
                Arc::new(
                    DatabaseQueue::new(db, "sqlite".into())
                        .with_reservation_timeout(Duration::from_secs(5))
                        .unwrap(),
                )
            } else {
                Arc::new(DatabaseQueue::new(db, "sqlite".into()))
            }
        }
        tokio::join!(
            async { prove_worker_delays(instance(false).await).await },
            async { prove_worker_delays(instance(true).await).await },
        );
    }

    #[tokio::test]
    async fn sqlite_rejects_retry_dates_outside_the_four_digit_year_range() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared(get_migration_sql("sqlite"))
            .await
            .unwrap();
        let queue = DatabaseQueue::new(db, "sqlite".into());
        let mut metadata = JobMetadata::new(&RetryJob { delays: vec![1] }).unwrap();
        // Imported metadata can bypass the normal constructor. The backend
        // still rejects a retry deadline beyond SQLite's four-digit calendar.
        metadata.backoff_secs = vec![300_000_000_000];
        assert!(matches!(
            queue.push(metadata).await,
            Err(QueueError::ConfigError(_))
        ));
        assert_eq!(queue.size("default").await.unwrap(), 0);
    }

    #[tokio::test]
    #[ignore = "requires RF_QUEUE_TEST_BACKOFF_POSTGRES_URL to point to an empty database"]
    async fn postgres_worker_respects_backoff_with_lease_reservations() {
        let url = std::env::var("RF_QUEUE_TEST_BACKOFF_POSTGRES_URL")
            .expect("dedicated PostgreSQL backoff fixture required");
        let options = url
            .parse::<sea_orm::sqlx::postgres::PgConnectOptions>()
            .unwrap();
        assert_eq!(options.get_host(), "127.0.0.1");
        assert!(options.get_socket().is_none());
        assert_eq!(options.get_database(), Some("rf_queue_backoff_test"));
        let db = Database::connect(&url).await.unwrap();
        db.execute_unprepared(get_migration_sql("postgres"))
            .await
            .unwrap();
        db.execute_unprepared(get_reservation_migration_sql())
            .await
            .unwrap();
        let queue = DatabaseQueue::new(db, "postgres".into())
            .with_reservation_timeout(Duration::from_secs(5))
            .unwrap();
        prove_worker_delays(Arc::new(queue)).await;
    }
}
