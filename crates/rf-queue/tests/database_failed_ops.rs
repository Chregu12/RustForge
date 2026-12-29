#![cfg(feature = "database")]

use async_trait::async_trait;
use rf_queue::{
    drivers::database::{failed_job_entry, get_migration_sql, DatabaseQueue},
    Job, JobMetadata, Queue, QueueError,
};
use sea_orm::{
    sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    ActiveValue::Set,
    ColumnTrait, ConnectionTrait, Database, DatabaseConnection, EntityTrait, QueryFilter,
    SqlxSqliteConnector,
};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct OperatorJob;

#[async_trait]
impl Job for OperatorJob {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "queue_operator_fixture"
    }
}

async fn fail_job(queue: &DatabaseQueue, name: &str) -> (i64, Uuid) {
    let trace = Uuid::new_v4();
    let mut job = JobMetadata::new(&OperatorJob).unwrap();
    job.queue = name.to_owned();
    job.trace_id = Some(trace);
    job.execute_at = Some(OffsetDateTime::now_utc() - Duration::seconds(10));
    let id = queue.push(job).await.unwrap();
    assert_eq!(queue.reserve(name).await.unwrap().unwrap().id, id);
    queue.fail(&id, "test failure").await.unwrap();
    let failed = queue.list_failed(Some(name)).await.unwrap();
    (failed.last().unwrap().id, trace)
}

async fn prove_scoped_concurrent_operations(first: DatabaseConnection, second: DatabaseConnection) {
    let connection = Uuid::new_v4().to_string();
    let writer = DatabaseQueue::new(first.clone(), connection.clone());
    let concurrent = DatabaseQueue::new(second, connection);
    let unrelated = DatabaseQueue::new(first.clone(), Uuid::new_v4().to_string());
    let name = format!("target-'--{}", Uuid::new_v4());
    let different = format!("other-{}", Uuid::new_v4());
    let (id, trace) = fail_job(&writer, &name).await;
    let (old_id, _) = fail_job(&writer, &different).await;
    let (foreign_id, _) = fail_job(&unrelated, &name).await;

    assert_eq!(writer.get_failed_jobs().await.unwrap().len(), 2);
    assert_eq!(writer.list_failed(Some(&name)).await.unwrap()[0].id, id);
    assert_eq!(
        writer
            .retry_failed(Some(id), Some(&different))
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        writer.retry_failed(Some(foreign_id), None).await.unwrap(),
        0
    );

    let (first_replay, second_replay) = tokio::join!(
        writer.retry_failed(Some(id), Some(&name)),
        concurrent.retry_failed(Some(id), Some(&name)),
    );
    assert_eq!(first_replay.unwrap() + second_replay.unwrap(), 1);
    let replayed = writer.reserve(&name).await.unwrap().unwrap();
    assert_eq!(replayed.trace_id, Some(trace));
    assert_eq!(replayed.attempts, 0);
    assert_eq!(replayed.execute_at, None);
    writer.complete(&replayed.id).await.unwrap();
    assert!(writer.reserve(&name).await.unwrap().is_none());
    assert!(writer.list_failed(Some(&name)).await.unwrap().is_empty());

    failed_job_entry::Entity::update_many()
        .set(failed_job_entry::ActiveModel {
            failed_at: Set(OffsetDateTime::now_utc() - Duration::hours(48)),
            ..Default::default()
        })
        .filter(failed_job_entry::Column::Id.is_in([old_id, foreign_id]))
        .exec(&first)
        .await
        .unwrap();
    let (recent_id, _) = fail_job(&writer, &different).await;
    assert_eq!(writer.flush_failed(Some(&name), Some(24)).await.unwrap(), 0);
    assert_eq!(
        writer
            .flush_failed(Some(&different), Some(24))
            .await
            .unwrap(),
        1
    );
    assert_eq!(writer.get_failed_jobs().await.unwrap()[0].id, recent_id);
    assert_eq!(writer.flush_failed(None, None).await.unwrap(), 1);
    assert_eq!(unrelated.get_failed_jobs().await.unwrap()[0].id, foreign_id);
    unrelated.flush_failed(None, None).await.unwrap();
}

async fn prove_rollback(db: &DatabaseConnection, block: &str, unblock: &str) {
    let queue = DatabaseQueue::new(db.clone(), Uuid::new_v4().to_string());
    let okay = "rf_queue_replay_allowed";
    let blocked = "rf_queue_replay_blocked";
    fail_job(&queue, okay).await;
    fail_job(&queue, blocked).await;
    db.execute_unprepared(block).await.unwrap();
    assert!(matches!(
        queue.retry_failed(None, None).await,
        Err(QueueError::Backend(_))
    ));
    assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 2);
    assert_eq!(queue.size(okay).await.unwrap(), 0);
    assert_eq!(queue.size(blocked).await.unwrap(), 0);
    db.execute_unprepared(unblock).await.unwrap();

    assert_eq!(queue.retry_failed_jobs().await.unwrap(), 2);
    assert!(queue.list_failed(None).await.unwrap().is_empty());
    let (poisoned, _) = fail_job(&queue, "rf_queue_replay_poison").await;
    failed_job_entry::Entity::update_many()
        .set(failed_job_entry::ActiveModel {
            payload: Set("malformed".into()),
            ..Default::default()
        })
        .filter(failed_job_entry::Column::Id.eq(poisoned))
        .exec(db)
        .await
        .unwrap();
    assert_eq!(queue.retry_failed(Some(poisoned), None).await.unwrap(), 0);
    assert_eq!(
        queue.list_failed(None).await.unwrap()[0].payload,
        "malformed"
    );

    queue.clear(okay).await.unwrap();
    queue.clear(blocked).await.unwrap();
    queue.flush_failed(None, None).await.unwrap();
}

#[tokio::test]
async fn sqlite_failed_queue_operators_are_scoped_and_atomic() {
    let path = std::env::temp_dir().join(format!(
        "rf queue operator Zürich {}.sqlite",
        Uuid::new_v4()
    ));
    struct RemoveFile(std::path::PathBuf);
    impl Drop for RemoveFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true);
    let _cleanup = RemoveFile(path);
    let first = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .unwrap();
    let second = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .unwrap();
    let first = SqlxSqliteConnector::from_sqlx_sqlite_pool(first);
    let second = SqlxSqliteConnector::from_sqlx_sqlite_pool(second);
    first
        .execute_unprepared(get_migration_sql("sqlite"))
        .await
        .unwrap();
    prove_scoped_concurrent_operations(first.clone(), second).await;
    prove_rollback(
        &first,
        "CREATE TRIGGER block_operator_replay BEFORE INSERT ON jobs \
         WHEN NEW.queue = 'rf_queue_replay_blocked' BEGIN SELECT RAISE(ABORT, 'blocked'); END",
        "DROP TRIGGER block_operator_replay",
    )
    .await;
}

#[tokio::test]
#[ignore = "requires a disposable PostgreSQL database via RF_QUEUE_TEST_POSTGRES_URL"]
async fn postgres_failed_queue_operators_are_scoped_and_atomic() {
    let url =
        std::env::var("RF_QUEUE_TEST_POSTGRES_URL").expect("PostgreSQL test service required");
    let first = Database::connect(url.as_str()).await.unwrap();
    let second = Database::connect(url.as_str()).await.unwrap();
    first
        .execute_unprepared(get_migration_sql("postgres"))
        .await
        .unwrap();
    prove_scoped_concurrent_operations(first.clone(), second).await;
    prove_rollback(
        &first,
        "ALTER TABLE jobs ADD CONSTRAINT block_operator_replay CHECK (queue <> 'rf_queue_replay_blocked')",
        "ALTER TABLE jobs DROP CONSTRAINT block_operator_replay",
    ).await;
}
