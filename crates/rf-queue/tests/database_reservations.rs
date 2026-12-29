#![cfg(feature = "database")]

use async_trait::async_trait;
use rf_queue::{
    drivers::database::{get_migration_sql, get_reservation_migration_sql, DatabaseQueue},
    Job, JobMetadata, JobOutcome, Queue, QueueError, Worker,
};
use sea_orm::{
    sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    ConnectionTrait, Database, DatabaseConnection, SqlxSqliteConnector,
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct ExampleJob {
    data: String,
}

#[async_trait]
impl Job for ExampleJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "database_reservation_example"
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(1)
    }
}

fn job() -> JobMetadata {
    JobMetadata::new(&ExampleJob {
        data: "payload".into(),
    })
    .unwrap()
}

fn driver(db: DatabaseConnection) -> DatabaseQueue {
    DatabaseQueue::new(db, "database-test".into())
        .with_reservation_timeout(Duration::from_millis(50))
        .unwrap()
}

async fn migrate(db: &DatabaseConnection, engine: &str) {
    db.execute_unprepared(get_migration_sql(engine))
        .await
        .unwrap();
    db.execute_unprepared(get_reservation_migration_sql())
        .await
        .unwrap();
}

struct SqliteDb {
    path: PathBuf,
}

impl SqliteDb {
    async fn create() -> (Self, DatabaseConnection) {
        let (fixture, db) = Self::create_without_leases().await;
        db.execute_unprepared(get_reservation_migration_sql())
            .await
            .unwrap();
        (fixture, db)
    }

    async fn create_without_leases() -> (Self, DatabaseConnection) {
        let path = std::env::temp_dir().join(format!(
            "rf queue reservations Zürich {}.sqlite",
            Uuid::new_v4()
        ));
        let fixture = Self { path };
        let db = fixture.connect().await;
        db.execute_unprepared(get_migration_sql("sqlite"))
            .await
            .unwrap();
        (fixture, db)
    }

    async fn connect(&self) -> DatabaseConnection {
        let options = SqliteConnectOptions::new()
            .filename(&self.path)
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
    }
}

impl Drop for SqliteDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        for suffix in ["-shm", "-wal", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.path.display()));
        }
    }
}

async fn expire_for_test(db: &DatabaseConnection, id: &str) {
    let id: i64 = id.parse().unwrap();
    db.execute_unprepared(&format!(
        "UPDATE jobs SET reservation_expires_at_ms = 0 WHERE id = {id}"
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn sqlite_aborted_worker_restarts_with_job_trace_and_retry_budget() {
    let (fixture, db) = SqliteDb::create().await;
    let first = Arc::new(driver(db));
    let mut metadata = job();
    let trace_id = Uuid::new_v4();
    metadata.trace_id = Some(trace_id);
    metadata.max_retries = 1;
    let id = first.push(metadata).await.unwrap();

    let started = Arc::new(Notify::new());
    let worker = Worker::new(first.clone()).handle::<ExampleJob>({
        let started = started.clone();
        move |job| {
            let started = started.clone();
            Box::pin(async move {
                assert_eq!(rf_core::current_trace_id(), Some(trace_id));
                assert_eq!(job.data, "payload");
                started.notify_one();
                std::future::pending().await
            })
        }
    });
    let running = tokio::spawn(worker.start_until(std::future::pending()));
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();

    let independent = driver(fixture.connect().await);
    assert!(independent.reserve_job("default").await.unwrap().is_none());
    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    drop(first);
    drop(independent);

    let db = fixture.connect().await;
    let restarted = Arc::new(driver(db.clone()));
    let processed = Arc::new(Notify::new());
    let worker = Worker::new(restarted.clone())
        .poll_interval(Duration::from_millis(20))
        .handle::<ExampleJob>({
            let processed = processed.clone();
            move |job| {
                let processed = processed.clone();
                Box::pin(async move {
                    assert_eq!(job.data, "payload");
                    assert_eq!(rf_core::current_trace_id(), Some(trace_id));
                    processed.notify_one();
                    Err(QueueError::JobFailed("final handler failure".into()))
                })
            }
        });
    timeout(
        Duration::from_secs(8),
        worker.start_until(processed.notified()),
    )
    .await
    .unwrap()
    .unwrap();

    let failed = restarted.get_failed_jobs().await.unwrap();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].exception.contains("final handler failure"));
    let payload = JobMetadata::from_bytes(failed[0].payload.as_bytes()).unwrap();
    assert_eq!(payload.id, id);
    assert_eq!(payload.trace_id, Some(trace_id));
    assert_eq!(payload.attempts, 1);
    assert!(!payload.can_retry());
    assert!(restarted.reserve_job("default").await.unwrap().is_none());
}

async fn prove_concurrent_recovery(first_db: DatabaseConnection, second_db: DatabaseConnection) {
    // This case explicitly expires the stale receipt with expire_for_test.
    // Keep the winning receipt valid across ten competing DB connections
    // and the stale-outcome checks, even on a slow or emulated CI machine.
    // The aborted-worker case above separately exercises real-time expiry.
    let concurrent_driver = |db| {
        DatabaseQueue::new(db, "database-test".into())
            .with_reservation_timeout(Duration::from_secs(60))
            .unwrap()
    };
    let first = concurrent_driver(first_db.clone());
    let second = concurrent_driver(second_db);
    let inspection = format!("inspection-{}", Uuid::new_v4());
    let mut scheduled = job();
    scheduled.queue.clone_from(&inspection);
    scheduled.execute_at = Some(time::OffsetDateTime::now_utc() + time::Duration::hours(1));
    first.push(scheduled).await.unwrap();
    assert_eq!(second.pending_size(&inspection).await.unwrap(), 0);
    assert_eq!(second.delayed_size(&inspection).await.unwrap(), 1);
    assert_eq!(
        second
            .creation_time_of_oldest_pending_job(&inspection)
            .await
            .unwrap(),
        None
    );
    let mut ready = job();
    ready.queue.clone_from(&inspection);
    let start = time::OffsetDateTime::now_utc() - time::Duration::seconds(1);
    let id = first.push(ready).await.unwrap();
    let created = second
        .creation_time_of_oldest_pending_job(&inspection)
        .await
        .unwrap()
        .unwrap();
    assert!(
        (start..=time::OffsetDateTime::now_utc() + time::Duration::seconds(1)).contains(&created)
    );
    assert_eq!(second.pending_size(&inspection).await.unwrap(), 1);
    let reserved = first.reserve_job(&inspection).await.unwrap().unwrap();
    assert_eq!(reserved.metadata().id, id);
    assert_eq!(second.pending_size(&inspection).await.unwrap(), 0);
    assert_eq!(second.reserved_size(&inspection).await.unwrap(), 1);
    assert_eq!(second.delayed_size(&inspection).await.unwrap(), 1);
    first
        .finish_job(reserved, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(second.reserved_size(&inspection).await.unwrap(), 0);
    first.clear(&inspection).await.unwrap();
    assert_eq!(second.delayed_size(&inspection).await.unwrap(), 0);
    let mut metadata = job();
    metadata.max_retries = 2;
    metadata.trace_id = Some(Uuid::new_v4());
    let trace_id = metadata.trace_id;
    let name = format!("lease-{}", Uuid::new_v4());
    metadata.queue.clone_from(&name);
    let id = first.push(metadata).await.unwrap();
    let stale = first.reserve_job(&name).await.unwrap().unwrap();
    assert_eq!(stale.metadata().id, id);
    assert_eq!(stale.metadata().attempts, 0);
    assert!(second.reserve_job(&name).await.unwrap().is_none());

    assert!(matches!(
        first.reserve(&name).await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(matches!(
        first.complete(&id).await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(matches!(
        first.fail(&id, "without receipt").await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(matches!(
        first.retry(stale.metadata().clone()).await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(matches!(
        first
            .finish_job(stale.metadata().clone().into(), JobOutcome::Completed)
            .await,
        Err(QueueError::ConfigError(_))
    ));

    expire_for_test(&first_db, &id).await;
    assert!(matches!(
        first.finish_job(stale.clone(), JobOutcome::Completed).await,
        Err(QueueError::JobNotFound(_))
    ));
    let claims = futures::future::join_all((0..10).map(|index| {
        let backend = if index % 2 == 0 { &first } else { &second };
        backend.reserve_job(&name)
    }))
    .await;
    let mut claims = claims.into_iter().filter_map(|result| result.unwrap());
    let current = claims.next().expect("a worker reclaims the expired job");
    assert!(claims.next().is_none());
    assert_eq!(first.reserved_size(&name).await.unwrap(), 1);
    assert_eq!(current.metadata().id, id);
    assert_eq!(current.metadata().trace_id, trace_id);
    assert_eq!(current.metadata().attempts, 1);
    assert!(current.metadata().can_retry());
    for outcome in [
        JobOutcome::Completed,
        JobOutcome::Retry("stale retry".into()),
        JobOutcome::Failed("stale failure".into()),
    ] {
        assert!(matches!(
            second.finish_job(stale.clone(), outcome).await,
            Err(QueueError::JobNotFound(_))
        ));
    }
    assert!(first
        .get_failed_jobs()
        .await
        .unwrap()
        .iter()
        .all(|job| job.queue != name));
    second
        .finish_job(current, JobOutcome::Retry("current retry".into()))
        .await
        .unwrap();
    let final_attempt = first.reserve_job(&name).await.unwrap().unwrap();
    assert_eq!(final_attempt.metadata().id, id);
    assert_eq!(final_attempt.metadata().trace_id, trace_id);
    assert_eq!(
        final_attempt.metadata().last_error.as_deref(),
        Some("current retry")
    );
    assert_eq!(final_attempt.metadata().attempts, 2);
    assert!(!final_attempt.metadata().can_retry());
    first
        .finish_job(final_attempt, JobOutcome::Completed)
        .await
        .unwrap();
    assert!(second.reserve_job(&name).await.unwrap().is_none());
}

#[tokio::test]
async fn sqlite_database_leases_reject_stale_outcomes_and_reclaim_once() {
    let (fixture, first) = SqliteDb::create().await;
    prove_concurrent_recovery(first, fixture.connect().await).await;
}

#[tokio::test]
#[ignore = "requires an empty PostgreSQL test database via RF_QUEUE_TEST_POSTGRES_URL"]
async fn postgres_database_leases_reject_stale_outcomes_and_reclaim_once() {
    let url =
        std::env::var("RF_QUEUE_TEST_POSTGRES_URL").expect("PostgreSQL test service required");
    let first = Database::connect(url.as_str()).await.unwrap();
    migrate(&first, "postgres").await;
    let second = Database::connect(url.as_str()).await.unwrap();
    #[cfg(feature = "after-commit")]
    transactional::prove_atomic_dispatch(&url, &first, &second).await;
    prove_concurrent_recovery(first, second).await;
}

#[tokio::test]
async fn sqlite_database_leases_roll_back_and_dead_letter_invalid_or_exhausted_jobs() {
    let (_fixture, db) = SqliteDb::create().await;
    let queue = driver(db.clone());
    let corrupt_id = queue.push(job()).await.unwrap().parse::<i64>().unwrap();
    db.execute_unprepared(&format!(
        "UPDATE jobs SET payload = 'broken' WHERE id = {corrupt_id}"
    ))
    .await
    .unwrap();
    db.execute_unprepared(
        "CREATE TRIGGER reject_dead_letter BEFORE INSERT ON failed_jobs \
         BEGIN SELECT RAISE(ABORT, 'insert rejected'); END",
    )
    .await
    .unwrap();
    assert!(matches!(
        queue.reserve_job("default").await,
        Err(QueueError::Backend(_))
    ));
    assert_eq!(queue.size("default").await.unwrap(), 1);
    assert!(queue.get_failed_jobs().await.unwrap().is_empty());
    db.execute_unprepared("DROP TRIGGER reject_dead_letter")
        .await
        .unwrap();

    let mut metadata = job();
    let trace_id = Some(Uuid::new_v4());
    metadata.trace_id = trace_id;
    metadata.max_retries = 0;
    let id = queue.push(metadata).await.unwrap();
    let exhausted = queue.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(exhausted.metadata().id, id);
    assert!(!exhausted.metadata().can_retry());
    expire_for_test(&db, &id).await;
    assert!(queue.reserve_job("default").await.unwrap().is_none());

    let failures = queue.get_failed_jobs().await.unwrap();
    assert_eq!(failures.len(), 2);
    let poison = failures
        .iter()
        .find(|job| job.exception == "Invalid job metadata")
        .unwrap();
    assert_eq!(poison.payload, "broken");
    let exhausted = failures
        .iter()
        .find(|job| job.exception.contains("Max retries exhausted"))
        .unwrap();
    let metadata = JobMetadata::from_bytes(exhausted.payload.as_bytes()).unwrap();
    assert_eq!(metadata.id, id);
    assert_eq!(metadata.trace_id, trace_id);
    assert_eq!(metadata.attempts, 1);
}

#[tokio::test]
async fn sqlite_lease_migration_keeps_existing_ready_jobs_and_legacy_claims() {
    let (_fixture, db) = SqliteDb::create_without_leases().await;
    let legacy = DatabaseQueue::new(db.clone(), "legacy".into());
    let legacy_id = legacy.push(job()).await.unwrap();
    assert_eq!(
        legacy.reserve("default").await.unwrap().unwrap().id,
        legacy_id
    );
    let ready_id = legacy.push(job()).await.unwrap();

    let leased = driver(db.clone());
    assert!(matches!(
        leased.reserve_job("default").await,
        Err(QueueError::Backend(_))
    ));
    db.execute_unprepared(get_reservation_migration_sql())
        .await
        .unwrap();
    let reservation = leased.reserve_job("default").await.unwrap().unwrap();
    assert_eq!(reservation.metadata().id, ready_id);
    leased
        .finish_job(reservation, JobOutcome::Completed)
        .await
        .unwrap();
    assert!(leased.reserve_job("default").await.unwrap().is_none());

    legacy.complete(&legacy_id).await.unwrap();
}

#[cfg(feature = "after-commit")]
mod transactional {
    use super::*;
    use rf_orm::DB;
    use rf_queue::Jobs;
    use sea_orm::TransactionTrait;

    #[derive(Serialize, Deserialize)]
    struct Receipt(String, u64);

    #[async_trait]
    impl Job for Receipt {
        fn job_type(&self) -> &'static str {
            "receipt"
        }
        fn queue(&self) -> &str {
            &self.0
        }
        fn dispatch_delay(&self) -> Duration {
            Duration::from_secs(self.1)
        }
        async fn handle(&self) -> Result<(), QueueError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn sqlite_queue_and_business_write_commit_together() {
        let (file, writer) = SqliteDb::create().await;
        let reader = file.connect().await;
        prove_atomic_dispatch(file.path.to_str().unwrap(), &writer, &reader).await;
        writer.close().await.unwrap();
        reader.close().await.unwrap();
    }

    pub(super) async fn prove_atomic_dispatch(
        source: &str,
        writer: &DatabaseConnection,
        reader: &DatabaseConnection,
    ) {
        let name = format!("atomic-{}", Uuid::new_v4());
        let consumer = driver(reader.clone());
        let receipt = || Receipt(name.clone(), 0);
        let dispatch = || Jobs::dispatch_in_transaction(receipt()).map_err(|e| e.to_string());
        DB::register_connection(&name, source).unwrap();
        DB::using(&name, || async {
            assert!(dispatch().is_err());
            let rolled_back = DB::transaction(|| async {
                dispatch()?;
                assert_eq!(consumer.size(&name).await.unwrap(), 0);
                Err::<(), _>("roll back".into())
            })
            .await;
            assert_eq!(rolled_back.unwrap_err(), "roll back");
            assert_eq!(consumer.size(&name).await.unwrap(), 0);
            let trace = Uuid::new_v4();
            let committed = rf_core::scope_trace_id(
                Some(trace),
                DB::transaction(|| async {
                    let ignored = DB::savepoint(|| async {
                        dispatch()?;
                        Err::<(), _>("discard".into())
                    })
                    .await;
                    assert_eq!(ignored.unwrap_err(), "discard");
                    let id = DB::savepoint(|| async { dispatch() }).await?;
                    assert_eq!(consumer.size(&name).await.unwrap(), 0);
                    Ok(id)
                }),
            )
            .await?;
            assert_eq!(consumer.size(&name).await.unwrap(), 1);
            let claim = consumer.reserve_job(&name).await.unwrap().unwrap();
            assert_eq!(claim.metadata().id, committed);
            assert_eq!(claim.metadata().trace_id, Some(trace));
            assert_eq!(claim.metadata().job_type, "receipt");
            consumer
                .finish_job(claim, JobOutcome::Completed)
                .await
                .unwrap();

            let delayed = DB::transaction(|| async {
                Jobs::dispatch_in_transaction(Receipt(name.clone(), 1))
                    .map_err(|error| error.to_string())
            })
            .await?;
            assert!(consumer.reserve_job(&name).await.unwrap().is_none());
            assert_eq!(consumer.delayed_size(&name).await.unwrap(), 1);
            let claim = tokio::time::timeout(Duration::from_secs(4), async {
                loop {
                    if let Some(claim) = consumer.reserve_job(&name).await.unwrap() {
                        break claim;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(claim.metadata().id, delayed);
            assert!(claim
                .metadata()
                .dispatch_id
                .as_deref()
                .is_some_and(|id| id != delayed));
            consumer
                .finish_job(claim, JobOutcome::Completed)
                .await
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        DB::unregister_connection(&name).unwrap();

        for commit in [false, true] {
            let transaction = writer.begin().await.unwrap();
            let metadata = JobMetadata::new(&receipt()).unwrap();
            let id = DatabaseQueue::push_in(&transaction, metadata)
                .await
                .unwrap();
            assert_eq!(consumer.size(&name).await.unwrap(), 0);
            if commit {
                transaction.commit().await.unwrap();
                let claim = consumer.reserve_job(&name).await.unwrap().unwrap();
                assert_eq!(claim.metadata().id, id);
                consumer
                    .finish_job(claim, JobOutcome::Completed)
                    .await
                    .unwrap();
            } else {
                transaction.rollback().await.unwrap();
            }
            assert_eq!(consumer.size(&name).await.unwrap(), 0);
        }
    }
}
