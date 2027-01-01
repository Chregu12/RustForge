//! Database queue backend driver
//!
//! Provides a database-backed queue solution using SeaORM.

use crate::{JobMetadata, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use time::{OffsetDateTime, Duration as TimeDuration};
use sea_orm::{
    entity::prelude::*, sea_query::Expr, ActiveModelBehavior, ActiveValue::NotSet, ColumnTrait,
    DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, Set, TransactionError, TransactionTrait,
};
use std::time::Duration;

/// Job entry entity
pub mod job_entry {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "jobs")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub queue: String,
        pub payload: String,
        pub attempts: i32,
        pub reserved_at: Option<OffsetDateTime>,
        pub available_at: OffsetDateTime,
        pub created_at: OffsetDateTime,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Failed job entry entity
pub mod failed_job_entry {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "failed_jobs")]
    pub struct Model {
        #[sea_orm(primary_key)]
        pub id: i64,
        pub connection: String,
        pub queue: String,
        pub payload: String,
        pub exception: String,
        pub failed_at: OffsetDateTime,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Database queue driver
///
/// Use a file-backed SQLite connection for local persistence. Create the queue
/// tables with [`get_migration_sql`] before installing the driver through
/// [`crate::Jobs::set_queue`]. Build the worker from [`crate::Jobs::queue`] to
/// share the configured backend with dispatch calls.
///
/// Use [`crate::Jobs::dispatch_async`] from async code so the runtime can drive
/// pool maintenance while the job is enqueued. The synchronous facade may
/// block the only thread available to the database runtime.
///
/// Reserved jobs require a worker to complete, release, or fail them. The
/// driver does not automatically reclaim reservations from a crashed worker.
/// See [`Self::recover_abandoned_reservations`] for manual recovery.
pub struct DatabaseQueue {
    db: DatabaseConnection,
    connection_name: String,
}

#[rf_macros::script_facade]
impl DatabaseQueue {
    /// Create a new database queue driver
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    /// * `connection_name` - Connection name for tracking
    ///
    /// # Example
    ///
    /// ```no_run
    /// use rf_queue::drivers::database::DatabaseQueue;
    /// use sea_orm::{Database, DatabaseConnection};
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let db = Database::connect("sqlite::memory:").await?;
    /// let queue = DatabaseQueue::new(db, "default".to_string());
    /// # Ok(())
    /// # }
    /// ```
    pub fn new(db: DatabaseConnection, connection_name: String) -> Self {
        Self {
            db,
            connection_name,
        }
    }

    /// Release reservations at least `min_age` old in the named queue.
    ///
    /// Call this only after all workers that can process the queue have stopped.
    /// The age filter alone cannot distinguish slow jobs from abandoned jobs.
    /// Released jobs keep their identity and attempt count. A job may already
    /// have performed work before its worker stopped, so ensure it can run again.
    pub async fn recover_abandoned_reservations(
        &self,
        queue: &str,
        min_age: Duration,
    ) -> QueueResult<u64> {
        if min_age.is_zero() {
            return Err(QueueError::ConfigError("Minimum reservation age must be positive".into()));
        }
        let cutoff = TimeDuration::try_from(min_age)
            .ok()
            .and_then(|age| OffsetDateTime::now_utc().checked_sub(age))
            .ok_or_else(|| QueueError::ConfigError("Minimum reservation age is too large".into()))?;

        let result = job_entry::Entity::update_many()
            .filter(job_entry::Column::Queue.eq(queue))
            .filter(job_entry::Column::ReservedAt.lte(cutoff))
            .col_expr(
                job_entry::Column::ReservedAt,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to recover abandoned reservations: {e}")))?;
        Ok(result.rows_affected)
    }

    /// Remove failed-job records older than the given number of hours.
    ///
    /// Completed jobs are removed by [`Queue::complete`]. Pending and
    /// reserved jobs are kept regardless of their age.
    pub async fn prune(&self, hours: i64) -> Result<u64, QueueError> {
        if hours < 0 {
            return Err(QueueError::ConfigError(
                "Failed-job retention must be non-negative".into(),
            ));
        }
        let cutoff = hours.checked_mul(3600).map(TimeDuration::seconds)
            .and_then(|duration| OffsetDateTime::now_utc().checked_sub(duration))
            .ok_or_else(|| QueueError::ConfigError("Failed-job retention is too large".into()))?;

        let result = failed_job_entry::Entity::delete_many()
            .filter(failed_job_entry::Column::FailedAt.lt(cutoff))
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to prune failed jobs: {e}")))?;

        Ok(result.rows_affected)
    }

    /// Get failed jobs
    pub async fn get_failed_jobs(&self) -> Result<Vec<failed_job_entry::Model>, QueueError> {
        failed_job_entry::Entity::find()
            .all(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to get failed jobs: {}", e)))
    }

    /// Requeue failed jobs as new jobs with fresh attempt counts.
    ///
    /// Each transfer commits independently. Malformed entries stay in the
    /// failed table and are reported after the valid entries are retried.
    pub async fn retry_failed_jobs(&self) -> Result<u64, QueueError> {
        let failed_jobs = self.get_failed_jobs().await?;
        let mut count = 0;
        let mut invalid = Vec::new();

        for failed_job in failed_jobs {
            match self.retry_failed_job(failed_job).await {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(QueueError::DeserializationError(message)) => invalid.push(message),
                Err(error) => return Err(error),
            }
        }

        if invalid.is_empty() {
            Ok(count)
        } else {
            Err(QueueError::DeserializationError(format!(
                "Requeued {count} jobs; invalid failed jobs: {}",
                invalid.join(", ")
            )))
        }
    }

    async fn retry_failed_job(&self, failed_job: failed_job_entry::Model) -> QueueResult<bool> {
        let id = failed_job.id;
        self.db
            .transaction(move |transaction| {
                Box::pin(async move {
                    // Delete first to claim the row. A concurrent caller that
                    // loses the claim observes zero rows affected.
                    let deleted = failed_job_entry::Entity::delete_by_id(id)
                        .exec(transaction)
                        .await
                        .map_err(|e| {
                            QueueError::Backend(format!("Failed to claim failed job {id}: {e}"))
                        })?;
                    if deleted.rows_affected == 0 {
                        return Ok(false);
                    }
                    let metadata = serde_json::from_str::<JobMetadata>(&failed_job.payload)
                        .map_err(|e| QueueError::DeserializationError(format!("{id} ({e})")))?;
                    Self::insert_job(transaction, metadata).await?;
                    Ok(true)
                })
            })
            .await
            .map_err(|error| match error {
                TransactionError::Connection(error) => {
                    QueueError::Backend(format!("Failed to transfer failed job {id}: {error}"))
                }
                TransactionError::Transaction(error) => error,
            })
    }

    async fn insert_job(db: &impl ConnectionTrait, metadata: JobMetadata) -> QueueResult<String> {
        let payload = serde_json::to_string(&metadata)
            .map_err(|e| QueueError::SerializationError(e.to_string()))?;

        let available_at = metadata.execute_at.unwrap_or_else(OffsetDateTime::now_utc);

        let active = job_entry::ActiveModel {
            id: NotSet,
            queue: Set(metadata.queue.clone()),
            payload: Set(payload),
            attempts: Set(0),
            reserved_at: Set(None),
            available_at: Set(available_at),
            created_at: Set(OffsetDateTime::now_utc()),
        };

        let result = active
            .insert(db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to push job: {}", e)))?;

        Ok(result.id.to_string())
    }
}

#[async_trait]
impl Queue for DatabaseQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        Self::insert_job(&self.db, metadata).await
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        loop {
            let now = OffsetDateTime::now_utc();
            let Some(job) = job_entry::Entity::find()
                .filter(job_entry::Column::Queue.eq(queue))
                .filter(job_entry::Column::ReservedAt.is_null())
                .filter(job_entry::Column::AvailableAt.lte(now))
                .order_by_asc(job_entry::Column::Id)
                .one(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to find job: {}", e)))?
            else {
                return Ok(None);
            };

            let attempts = job.attempts.checked_add(1).ok_or_else(|| {
                QueueError::Backend(format!("Attempt count overflow for job {}", job.id))
            })?;
            // Claim this attempt only if the row is still available. A competing
            // worker may have reserved or released it since our SELECT.
            let result = job_entry::Entity::update_many()
                .filter(job_entry::Column::Id.eq(job.id))
                .filter(job_entry::Column::Attempts.eq(job.attempts))
                .filter(job_entry::Column::ReservedAt.is_null())
                .filter(job_entry::Column::AvailableAt.lte(now))
                .col_expr(job_entry::Column::ReservedAt, Expr::value(now))
                .col_expr(job_entry::Column::Attempts, Expr::value(attempts))
                .exec(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to reserve job: {}", e)))?;
            if result.rows_affected == 0 {
                continue;
            }

            let mut metadata: JobMetadata = serde_json::from_str(&job.payload)
                .map_err(|e| QueueError::DeserializationError(e.to_string()))?;
            metadata.id = job.id.to_string();
            metadata.attempts = attempts as u32;
            return Ok(Some(metadata));
        }
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let id: i64 = job_id
            .parse()
            .map_err(|e| QueueError::Backend(format!("Invalid job ID: {}", e)))?;

        job_entry::Entity::delete_by_id(id)
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to complete job: {}", e)))?;

        Ok(())
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let id: i64 = job_id
            .parse()
            .map_err(|e| QueueError::Backend(format!("Invalid job ID: {}", e)))?;

        let transaction = self.db.begin().await.map_err(|e| {
            QueueError::Backend(format!("Failed to begin dead-letter transfer: {e}"))
        })?;
        let job = job_entry::Entity::find_by_id(id)
            .one(&transaction)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to find job: {}", e)))?
            .ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;

        // Create failed job entry
        let failed = failed_job_entry::ActiveModel {
            id: NotSet,
            connection: Set(self.connection_name.clone()),
            queue: Set(job.queue.clone()),
            payload: Set(job.payload.clone()),
            exception: Set(error.to_string()),
            failed_at: Set(OffsetDateTime::now_utc()),
        };

        failed.insert(&transaction).await.map_err(|e| {
            QueueError::Backend(format!("Failed to create failed job entry: {}", e))
        })?;

        // Delete from jobs table
        let deleted = job_entry::Entity::delete_by_id(id)
            .exec(&transaction)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to delete job: {}", e)))?;
        if deleted.rows_affected == 0 {
            return Err(QueueError::JobNotFound(job_id.to_string()));
        }
        transaction.commit().await.map_err(|e| {
            QueueError::Backend(format!("Failed to commit dead-letter transfer: {e}"))
        })
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        if !metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".to_string()));
        }

        let id: i64 = metadata
            .id
            .parse()
            .map_err(|e| QueueError::Backend(format!("Invalid job ID: {}", e)))?;
        let attempts = i32::try_from(metadata.attempts)
            .map_err(|_| QueueError::Backend(format!("Invalid attempt count for job {id}")))?;
        let payload = serde_json::to_string(&metadata)
            .map_err(|e| QueueError::SerializationError(e.to_string()))?;
        let available_at = metadata.execute_at.unwrap_or_else(OffsetDateTime::now_utc);

        // Release this reservation in place. An outdated attempt cannot release a
        // newer reservation of the same job, and retries never reset the counter.
        let result = job_entry::Entity::update_many()
            .filter(job_entry::Column::Id.eq(id))
            .filter(job_entry::Column::Attempts.eq(attempts))
            .filter(job_entry::Column::ReservedAt.is_not_null())
            .col_expr(
                job_entry::Column::ReservedAt,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .col_expr(job_entry::Column::AvailableAt, Expr::value(available_at))
            .col_expr(job_entry::Column::Payload, Expr::value(payload))
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to release job for retry: {e}")))?;

        if result.rows_affected == 0 {
            return Err(QueueError::JobNotFound(metadata.id));
        }
        Ok(())
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let count = job_entry::Entity::find()
            .filter(job_entry::Column::Queue.eq(queue))
            .filter(job_entry::Column::ReservedAt.is_null())
            .count(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to count jobs: {}", e)))?;

        Ok(count as usize)
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        job_entry::Entity::delete_many()
            .filter(job_entry::Column::Queue.eq(queue))
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to clear queue: {}", e)))?;

        Ok(())
    }
}

/// Migration helper to create the jobs and failed_jobs tables
pub fn get_migration_sql(database_type: &str) -> &'static str {
    match database_type {
        "postgres" | "postgresql" => {
            r#"
CREATE TABLE IF NOT EXISTS jobs (
    id BIGSERIAL PRIMARY KEY,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    reserved_at TIMESTAMP WITH TIME ZONE,
    available_at TIMESTAMP WITH TIME ZONE NOT NULL,
    created_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_jobs_queue_reserved ON jobs(queue, reserved_at);
CREATE INDEX IF NOT EXISTS idx_jobs_available ON jobs(available_at);

CREATE TABLE IF NOT EXISTS failed_jobs (
    id BIGSERIAL PRIMARY KEY,
    connection VARCHAR(255) NOT NULL,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    exception TEXT NOT NULL,
    failed_at TIMESTAMP WITH TIME ZONE NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_failed_jobs_queue ON failed_jobs(queue);
"#
        }
        "mysql" => {
            r#"
CREATE TABLE IF NOT EXISTS jobs (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    reserved_at TIMESTAMP NULL,
    available_at TIMESTAMP NOT NULL,
    created_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    INDEX idx_jobs_queue_reserved (queue, reserved_at),
    INDEX idx_jobs_available (available_at)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

CREATE TABLE IF NOT EXISTS failed_jobs (
    id BIGINT AUTO_INCREMENT PRIMARY KEY,
    connection VARCHAR(255) NOT NULL,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    exception TEXT NOT NULL,
    failed_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    INDEX idx_failed_jobs_queue (queue)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
"#
        }
        "sqlite" => {
            r#"
CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    queue TEXT NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    reserved_at TEXT,
    available_at TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_jobs_queue_reserved ON jobs(queue, reserved_at);
CREATE INDEX IF NOT EXISTS idx_jobs_available ON jobs(available_at);

CREATE TABLE IF NOT EXISTS failed_jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    connection TEXT NOT NULL,
    queue TEXT NOT NULL,
    payload TEXT NOT NULL,
    exception TEXT NOT NULL,
    failed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE INDEX IF NOT EXISTS idx_failed_jobs_queue ON failed_jobs(queue);
"#
        }
        _ => {
            r#"
CREATE TABLE jobs (
    id BIGINT PRIMARY KEY,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    reserved_at TIMESTAMP NULL,
    available_at TIMESTAMP NOT NULL,
    created_at TIMESTAMP NOT NULL
);

CREATE INDEX idx_jobs_queue_reserved ON jobs(queue, reserved_at);
CREATE INDEX idx_jobs_available ON jobs(available_at);

CREATE TABLE failed_jobs (
    id BIGINT PRIMARY KEY,
    connection VARCHAR(255) NOT NULL,
    queue VARCHAR(255) NOT NULL,
    payload TEXT NOT NULL,
    exception TEXT NOT NULL,
    failed_at TIMESTAMP NOT NULL
);

CREATE INDEX idx_failed_jobs_queue ON failed_jobs(queue);
"#
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Job;
    use sea_orm::{Database, DatabaseBackend, Schema};
    use serde::{Deserialize, Serialize};

    #[derive(Serialize, Deserialize, Clone)]
    struct TestJob {
        data: String,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self) -> Result<(), QueueError> {
            Ok(())
        }

        fn job_type(&self) -> &'static str {
            "test_job"
        }
    }

    async fn setup_test_db() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:")
            .await
            .expect("Failed to connect to test database");

        // Create schema
        let schema = Schema::new(DatabaseBackend::Sqlite);

        let jobs_stmt = schema.create_table_from_entity(job_entry::Entity);
        db.execute(&jobs_stmt)
            .await
            .expect("Failed to create jobs table");

        let failed_stmt = schema.create_table_from_entity(failed_job_entry::Entity);
        db.execute(&failed_stmt)
            .await
            .expect("Failed to create failed_jobs table");

        db
    }

    async fn save_failed_job(queue: &DatabaseQueue, data: &str) {
        let metadata = JobMetadata::new(&TestJob { data: data.into() }).unwrap();
        queue.push(metadata).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        queue.fail(&reserved.id, "test failure").await.unwrap();
    }

    #[tokio::test]
    async fn test_database_queue_push_and_reserve() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db, "test".to_string());

        let job = TestJob {
            data: "test".to_string(),
        };
        let metadata = JobMetadata::new(&job).unwrap();

        // Push job
        let job_id = queue.push(metadata).await.unwrap();
        assert!(!job_id.is_empty());

        // Reserve job
        let reserved = queue.reserve("default").await.unwrap();
        assert!(reserved.is_some());

        let reserved_metadata = reserved.unwrap();
        assert_eq!(reserved_metadata.job_type, "test_job");
        assert_eq!(reserved_metadata.attempts, 1);
    }

    #[tokio::test]
    async fn test_database_queue_complete() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db, "test".to_string());

        let job = TestJob {
            data: "test".to_string(),
        };
        let metadata = JobMetadata::new(&job).unwrap();

        let job_id = queue.push(metadata).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.id, job_id);

        // Complete job
        queue.complete(&reserved.id).await.unwrap();

        // Verify queue is empty
        let size = queue.size("default").await.unwrap();
        assert_eq!(size, 0);
    }

    #[tokio::test]
    async fn database_queue_releases_only_the_current_attempt() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        let id = queue
            .push(JobMetadata::new(&TestJob { data: "test".into() }).unwrap())
            .await
            .unwrap();

        let first = queue.reserve("default").await.unwrap().unwrap();
        queue.retry(first.clone()).await.unwrap();
        let mut second = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(second.id, id);
        assert_eq!(second.attempts, first.attempts + 1);
        assert!(matches!(
            queue.retry(first).await,
            Err(QueueError::JobNotFound(_))
        ));

        let next_attempt = OffsetDateTime::now_utc() + TimeDuration::hours(1);
        second.execute_at = Some(next_attempt);
        second.mark_error("retry later".into());
        queue.retry(second).await.unwrap();
        assert!(queue.reserve("default").await.unwrap().is_none());

        let row = job_entry::Entity::find_by_id(id.parse::<i64>().unwrap())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.available_at, next_attempt);
        let metadata: JobMetadata = serde_json::from_str(&row.payload).unwrap();
        assert_eq!(metadata.last_error.as_deref(), Some("retry later"));
    }

    #[tokio::test]
    async fn concurrent_reservations_claim_a_job_only_once() {
        let queue = DatabaseQueue::new(setup_test_db().await, "test".into());
        let id = queue
            .push(JobMetadata::new(&TestJob { data: "test".into() }).unwrap())
            .await
            .unwrap();

        let results = futures::future::join_all((0..8).map(|_| queue.reserve("default"))).await;
        let reservations: Vec<_> = results.into_iter().filter_map(Result::unwrap).collect();
        assert_eq!(reservations.len(), 1);
        assert_eq!(reservations[0].id, id);
        assert_eq!(reservations[0].attempts, 1);
    }

    #[tokio::test]
    async fn worker_reports_acknowledgement_failure() {
        let db = setup_test_db().await;
        db.execute_unprepared(
            "CREATE TRIGGER reject_ack BEFORE DELETE ON jobs
             BEGIN SELECT RAISE(ABORT, 'acknowledgement rejected'); END;",
        )
        .await
        .unwrap();
        let queue = std::sync::Arc::new(DatabaseQueue::new(db, "test".into()));
        let worker = crate::Worker::new(queue.clone()).register::<TestJob>();
        let new_job = || JobMetadata::new(&TestJob { data: "test".into() }).unwrap();

        queue.push(new_job()).await.unwrap();
        let error = worker.work_once().await.unwrap_err();
        assert!(matches!(
            error,
            QueueError::Backend(message) if message.contains("acknowledgement rejected")
        ));

        queue.push(new_job()).await.unwrap();
        let error = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            worker.concurrency(2).start(),
        )
        .await
        .expect("worker should return when a task hits a backend error")
        .unwrap_err();
        assert!(matches!(
            error,
            QueueError::Backend(message) if message.contains("acknowledgement rejected")
        ));
    }

    #[tokio::test]
    async fn worker_reports_retry_and_dead_letter_failures() {
        let db = setup_test_db().await;
        db.execute_unprepared(
            "CREATE TRIGGER reject_retry BEFORE UPDATE OF reserved_at ON jobs
             WHEN NEW.reserved_at IS NULL
             BEGIN SELECT RAISE(ABORT, 'retry rejected'); END;
             CREATE TRIGGER reject_dead_letter BEFORE INSERT ON failed_jobs
             BEGIN SELECT RAISE(ABORT, 'dead-letter rejected'); END;",
        )
        .await
        .unwrap();
        let queue = std::sync::Arc::new(DatabaseQueue::new(db, "test".into()));
        let new_job = || JobMetadata::new(&TestJob { data: "test".into() }).unwrap();

        queue.push(new_job()).await.unwrap();
        let worker = crate::Worker::new(queue.clone()).handle::<TestJob>(|_| {
            Box::pin(async { Err(QueueError::JobFailed("failure".into())) })
        });
        let error = worker.work_once().await.unwrap_err();
        assert!(matches!(
            error,
            QueueError::Backend(message) if message.contains("retry rejected")
        ));

        queue.push(new_job()).await.unwrap();
        let worker = crate::Worker::new(queue);
        let error = worker.work_once().await.unwrap_err();
        assert!(matches!(
            error,
            QueueError::Backend(message) if message.contains("dead-letter rejected")
        ));
    }

    #[tokio::test]
    async fn test_database_queue_fail() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db, "test".to_string());

        let job = TestJob {
            data: "test".to_string(),
        };
        let metadata = JobMetadata::new(&job).unwrap();

        queue.push(metadata).await.unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();

        // Fail job
        queue
            .fail(&reserved.id, "Test error")
            .await
            .unwrap();

        // Verify job is in failed_jobs
        let failed_jobs = queue.get_failed_jobs().await.unwrap();
        assert_eq!(failed_jobs.len(), 1);
    }

    #[tokio::test]
    async fn dead_letter_transfer_rolls_back_when_job_deletion_fails() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        let id = queue
            .push(JobMetadata::new(&TestJob { data: "test".into() }).unwrap())
            .await
            .unwrap();
        queue.reserve("default").await.unwrap().unwrap();
        db.execute_unprepared(
            "CREATE TRIGGER reject_delete BEFORE DELETE ON jobs
             BEGIN SELECT RAISE(ABORT, 'job deletion rejected'); END;",
        )
        .await
        .unwrap();

        let error = queue.fail(&id, "test failure").await.unwrap_err();
        assert!(matches!(
            error,
            QueueError::Backend(message) if message.contains("job deletion rejected")
        ));
        assert!(queue.get_failed_jobs().await.unwrap().is_empty());
        let reservation = job_entry::Entity::find_by_id(id.parse::<i64>().unwrap())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(reservation.reserved_at.is_some());

        db.execute_unprepared("DROP TRIGGER reject_delete").await.unwrap();
        queue.fail(&id, "test failure").await.unwrap();
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 1);
        assert!(job_entry::Entity::find().all(&db).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_removes_only_failed_jobs_outside_the_retention_window() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        let new_job = || JobMetadata::new(&TestJob { data: "test".into() }).unwrap();

        for error in ["old failure", "recent failure"] {
            let id = queue.push(new_job()).await.unwrap();
            queue.reserve("default").await.unwrap().unwrap();
            queue.fail(&id, error).await.unwrap();
        }
        let old = OffsetDateTime::now_utc() - TimeDuration::hours(48);
        failed_job_entry::Entity::update_many()
            .filter(failed_job_entry::Column::Exception.eq("old failure"))
            .col_expr(failed_job_entry::Column::FailedAt, Expr::value(old))
            .exec(&db)
            .await
            .unwrap();

        let reserved = queue.push(new_job()).await.unwrap();
        assert_eq!(
            queue.reserve("default").await.unwrap().unwrap().id,
            reserved
        );
        let pending = queue.push(new_job()).await.unwrap();
        job_entry::Entity::update_many()
            .col_expr(job_entry::Column::CreatedAt, Expr::value(old))
            .exec(&db)
            .await
            .unwrap();

        for invalid in [-1, i64::MAX, 10_000_000_000] {
            assert!(matches!(
                queue.prune(invalid).await,
                Err(QueueError::ConfigError(_))
            ));
        }
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 2);
        assert_eq!(queue.prune(24).await.unwrap(), 1);
        assert_eq!(queue.prune(24).await.unwrap(), 0);
        let failed = queue.get_failed_jobs().await.unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].exception, "recent failure");

        let reservation = job_entry::Entity::find_by_id(reserved.parse::<i64>().unwrap())
            .one(&db)
            .await
            .unwrap()
            .unwrap();
        assert!(reservation.reserved_at.is_some());
        assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, pending);
    }

    #[tokio::test]
    async fn failed_job_requeue_rolls_back_if_insert_fails() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        save_failed_job(&queue, "retry me").await;
        db.execute_unprepared(
            "CREATE TRIGGER reject_requeue BEFORE INSERT ON jobs
             BEGIN SELECT RAISE(ABORT, 'requeue rejected'); END;",
        )
        .await
        .unwrap();

        assert!(matches!(
            queue.retry_failed_jobs().await,
            Err(QueueError::Backend(message)) if message.contains("requeue rejected")
        ));
        assert!(job_entry::Entity::find().all(&db).await.unwrap().is_empty());
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 1);

        db.execute_unprepared("DROP TRIGGER reject_requeue").await.unwrap();
        assert_eq!(queue.retry_failed_jobs().await.unwrap(), 1);
        assert!(queue.get_failed_jobs().await.unwrap().is_empty());
        let job = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(job.deserialize::<TestJob>().unwrap().data, "retry me");
        assert_eq!(job.attempts, 1);
    }

    #[tokio::test]
    async fn concurrent_failed_job_requeues_transfer_one_copy() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        save_failed_job(&queue, "retry me once").await;
        let failed_job = queue.get_failed_jobs().await.unwrap().pop().unwrap();

        // Both contenders have read the same failed row before either claims it.
        let (first, second) = tokio::join!(
            queue.retry_failed_job(failed_job.clone()),
            queue.retry_failed_job(failed_job),
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert_eq!(job_entry::Entity::find().all(&db).await.unwrap().len(), 1);
        assert!(queue.get_failed_jobs().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_job_requeue_preserves_and_reports_malformed_payloads() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".into());
        save_failed_job(&queue, "corrupt this").await;
        let malformed = queue.get_failed_jobs().await.unwrap().pop().unwrap();
        failed_job_entry::Entity::update_many()
            .filter(failed_job_entry::Column::Id.eq(malformed.id))
            .col_expr(failed_job_entry::Column::Payload, Expr::value("{invalid"))
            .exec(&db)
            .await
            .unwrap();
        save_failed_job(&queue, "valid payload").await;

        assert!(matches!(
            queue.retry_failed_jobs().await,
            Err(QueueError::DeserializationError(message))
                if message.contains(&format!("invalid failed jobs: {} (", malformed.id))
        ));
        let remaining = queue.get_failed_jobs().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, malformed.id);
        assert_eq!(remaining[0].payload, "{invalid");
        let job = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(job.deserialize::<TestJob>().unwrap().data, "valid payload");
    }
}
