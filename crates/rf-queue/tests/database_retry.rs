#![cfg(feature = "database")]

use async_trait::async_trait;
use rf_queue::drivers::database::{get_migration_sql, job_entry};
use rf_queue::drivers::DatabaseQueue;
use rf_queue::{Job, JobMetadata, Jobs, MemoryQueue, Queue, QueueError, Worker};
use sea_orm::{
    sea_query::Expr,
    sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    SqlxSqliteConnector,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("rf-queue-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    async fn connect(&self) -> DatabaseConnection {
        let options = SqliteConnectOptions::new()
            .filename(self.0.join("test queue Zürich.sqlite"))
            .create_if_missing(true);
        let pool = SqlitePoolOptions::new()
            .connect_with(options)
            .await
            .unwrap();
        SqlxSqliteConnector::from_sqlx_sqlite_pool(pool)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Serialize, Deserialize)]
struct RetryJob;

#[async_trait]
impl Job for RetryJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Err(QueueError::JobFailed("test failure".into()))
    }

    fn job_type(&self) -> &'static str {
        "database-retry-test"
    }

    fn max_retries(&self) -> u32 {
        1
    }
}

#[derive(Serialize, Deserialize)]
struct SuccessfulJob;

#[async_trait]
impl Job for SuccessfulJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "database-ack-test"
    }
}

#[tokio::test(flavor = "current_thread")]
async fn database_queue_preserves_retry_across_reopen_and_acknowledges_jobs() {
    let directory = TestDirectory::new();
    let db = directory.connect().await;
    db.execute_unprepared(get_migration_sql("sqlite"))
        .await
        .unwrap();

    Jobs::set_queue(Arc::new(DatabaseQueue::new(db.clone(), "test".into())));
    let id: i64 = Jobs::dispatch_async(RetryJob)
        .await
        .unwrap()
        .parse()
        .unwrap();
    let worker = Worker::new(Jobs::queue()).register::<RetryJob>();
    assert!(worker.work_once().await.unwrap());

    let rows = job_entry::Entity::find().all(&db).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, id);
    assert_eq!(rows[0].attempts, 1);
    assert!(rows[0].reserved_at.is_none());

    drop(worker);
    Jobs::set_queue(Arc::new(MemoryQueue::new()));
    db.close().await.unwrap();

    let db = directory.connect().await;
    let queue = Arc::new(DatabaseQueue::new(db.clone(), "test".into()));
    Jobs::set_queue(queue.clone());
    let worker = Worker::new(Jobs::queue())
        .register::<RetryJob>()
        .register::<SuccessfulJob>();
    assert!(worker.work_once().await.unwrap());
    assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 1);
    assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 0);
    assert!(!worker.work_once().await.unwrap());

    Jobs::dispatch_async(SuccessfulJob).await.unwrap();
    assert!(worker.work_once().await.unwrap());
    assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 0);

    Jobs::dispatch_later_async(SuccessfulJob, Duration::from_secs(3600))
        .await
        .unwrap();
    assert!(!worker.work_once().await.unwrap());
    assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 1);

    Jobs::set_queue(Arc::new(MemoryQueue::new()));
    db.close().await.unwrap();
}

#[tokio::test]
async fn recovery_after_reopen_releases_only_old_reservations_in_the_named_queue() {
    let directory = TestDirectory::new();
    let db = directory.connect().await;
    db.execute_unprepared(get_migration_sql("sqlite"))
        .await
        .unwrap();
    let queue = DatabaseQueue::new(db.clone(), "test".into());

    let old = queue
        .push(JobMetadata::new(&SuccessfulJob).unwrap())
        .await
        .unwrap();
    let fresh = queue
        .push(JobMetadata::new(&SuccessfulJob).unwrap())
        .await
        .unwrap();
    let mut other = JobMetadata::new(&SuccessfulJob).unwrap();
    other.queue = "other".into();
    let other = queue.push(other).await.unwrap();
    assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, old);
    assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, fresh);
    assert_eq!(queue.reserve("other").await.unwrap().unwrap().id, other);

    let old_ids = [old.parse::<i64>().unwrap(), other.parse::<i64>().unwrap()];
    job_entry::Entity::update_many()
        .filter(job_entry::Column::Id.is_in(old_ids))
        .col_expr(
            job_entry::Column::ReservedAt,
            Expr::val(time::OffsetDateTime::now_utc() - time::Duration::hours(2)),
        )
        .exec(&db)
        .await
        .unwrap();

    drop(queue);
    db.close().await.unwrap();
    let db = directory.connect().await;
    let queue = DatabaseQueue::new(db.clone(), "test".into());
    assert!(queue.reserve("default").await.unwrap().is_none());
    assert!(queue
        .recover_abandoned_reservations("default", Duration::ZERO)
        .await
        .is_err());

    let min_age = Duration::from_secs(3600);
    assert_eq!(
        queue
            .recover_abandoned_reservations("default", min_age)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        queue
            .recover_abandoned_reservations("default", min_age)
            .await
            .unwrap(),
        0
    );
    let recovered = queue.reserve("default").await.unwrap().unwrap();
    assert_eq!(recovered.id, old);
    assert_eq!(recovered.attempts, 1);
    queue.complete(&recovered.id).await.unwrap();
    assert!(queue.reserve("default").await.unwrap().is_none());
    assert!(queue.reserve("other").await.unwrap().is_none());
    drop(queue);
    db.close().await.unwrap();
}
