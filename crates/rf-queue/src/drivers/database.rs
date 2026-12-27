//! Database queue backend driver
//!
//! Provides a database-backed queue solution using SeaORM.

use crate::{JobMetadata, JobOutcome, JobReservation, Queue, QueueError, QueueResult};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use sea_orm::{
    entity::prelude::*,
    sea_query::{Alias, Condition, Expr, ExprTrait},
    ActiveModelBehavior,
    ActiveValue::NotSet,
    ColumnTrait, DatabaseConnection, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder,
    Set, TransactionTrait,
};
use std::time::Duration;
use uuid::Uuid;

const RESERVATION_TOKEN: &str = "reservation_token";
const LEASE_EXPIRY: &str = "reservation_expires_at_ms";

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
        pub reserved_at: Option<DateTime<Utc>>,
        pub available_at: DateTime<Utc>,
        pub created_at: DateTime<Utc>,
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
        pub failed_at: DateTime<Utc>,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Database queue driver
pub struct DatabaseQueue {
    db: DatabaseConnection,
    connection_name: String,
    reservation_timeout: Option<Duration>,
}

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
            reservation_timeout: None,
        }
    }

    /// Enable recovery of jobs abandoned by stopped workers.
    ///
    /// Apply [`get_reservation_migration_sql`] before enabling this on every
    /// worker for a queue. Stop and drain legacy consumers before switching.
    /// Existing legacy reservations have no deadline and need reconciliation.
    ///
    /// A lease covers at least the configured timeout and the handler timeout
    /// plus one second. Workers must have synchronized UTC clocks. A reclaimed
    /// reservation consumes the previous attempt and can repeat side effects.
    /// Use idempotent handlers. Manual consumers use [`Queue::reserve_job`]
    /// and [`Queue::finish_job`] while recovery is enabled.
    pub fn with_reservation_timeout(mut self, timeout: Duration) -> QueueResult<Self> {
        let deadline = ChronoDuration::from_std(timeout)
            .ok()
            .and_then(|duration| Utc::now().checked_add_signed(duration));
        if timeout.is_zero() || deadline.is_none() {
            return Err(QueueError::ConfigError(
                "Database reservation timeout must be positive and fit in milliseconds".into(),
            ));
        }
        self.reservation_timeout = Some(timeout);
        Ok(self)
    }

    fn require_legacy_reservations(&self) -> QueueResult<()> {
        if self.reservation_timeout.is_some() {
            return Err(QueueError::ConfigError(
                "Database reservation recovery requires reserve_job and finish_job".into(),
            ));
        }
        Ok(())
    }

    async fn reserve_leased(
        &self,
        queue: &str,
        timeout: Duration,
    ) -> QueueResult<Option<JobReservation>> {
        use job_entry::Column;
        loop {
            let now = Utc::now();
            let job = job_entry::Entity::find()
                .filter(Column::Queue.eq(queue))
                .filter(available_for_lease(now))
                .order_by_asc(Column::Id)
                .one(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to find eligible job: {e}")))?;
            let Some(job) = job else { return Ok(None) };

            // Both reclamation and dead-lettering use the selected generation.
            // If another worker won the race, start again with a fresh read.
            let selected = job_generation(&job).add(available_for_lease(now));
            let decoded = JobMetadata::from_bytes(job.payload.as_bytes());
            let mut metadata = match decoded {
                Ok(metadata) => metadata,
                Err(_) => {
                    self.move_to_failed(job.queue, job.payload, selected, "Invalid job metadata")
                        .await?;
                    continue;
                }
            };
            let Ok(attempts) = u32::try_from(job.attempts) else {
                self.move_to_failed(
                    job.queue,
                    job.payload,
                    selected,
                    "Invalid job attempt count",
                )
                .await?;
                continue;
            };
            if metadata.dispatch_id.is_none() {
                metadata.dispatch_id = Some(metadata.id.clone());
            }
            metadata.id = job.id.to_string();
            metadata.queue = job.queue.clone();
            metadata.attempts = attempts;
            if attempts > metadata.max_retries {
                self.move_to_failed(
                    job.queue,
                    encode_metadata(&metadata)?,
                    selected,
                    "Max retries exhausted after reservation expiry",
                )
                .await?;
                continue;
            }

            let started = Utc::now();
            let lease = timeout.max(
                Duration::from_secs(std::cmp::max(metadata.timeout_secs, 1))
                    .saturating_add(Duration::from_secs(1)),
            );
            let next_attempt = job.attempts.checked_add(1);
            let expires =
                millis(lease).and_then(|lease| started.timestamp_millis().checked_add(lease));
            let (Some(next_attempt), Some(expires)) = (next_attempt, expires) else {
                self.move_to_failed(
                    job.queue,
                    encode_metadata(&metadata)?,
                    selected,
                    "Invalid job reservation budget",
                )
                .await?;
                continue;
            };

            let token = Uuid::new_v4();
            let claimed = job_entry::Entity::update_many()
                .set(job_entry::ActiveModel {
                    reserved_at: Set(Some(started)),
                    attempts: Set(next_attempt),
                    ..Default::default()
                })
                .col_expr(
                    Alias::new(RESERVATION_TOKEN),
                    Expr::val(token.simple().to_string()),
                )
                .col_expr(Alias::new(LEASE_EXPIRY), Expr::val(expires))
                .filter(selected)
                .exec(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to claim database lease: {e}")))?;
            if claimed.rows_affected == 1 {
                return Ok(Some(JobReservation {
                    receipt: Some(token.as_bytes().to_vec()),
                    ..metadata.into()
                }));
            }
        }
    }

    // Delete first so concurrent transitions never insert a second failed row.
    // Both mutations commit together, including when the entry was malformed.
    async fn move_to_failed(
        &self,
        queue: String,
        payload: String,
        selected: Condition,
        error: &str,
    ) -> QueueResult<bool> {
        let tx = self.db.begin().await.map_err(|e| {
            QueueError::Backend(format!("Failed to start failed job transition: {e}"))
        })?;
        let removed = job_entry::Entity::delete_many()
            .filter(selected)
            .exec(&tx)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to delete job: {e}")))?;
        if removed.rows_affected == 0 {
            return Ok(false);
        }

        failed_job_entry::ActiveModel {
            id: NotSet,
            connection: Set(self.connection_name.clone()),
            queue: Set(queue),
            payload: Set(payload),
            exception: Set(error.to_string()),
            failed_at: Set(Utc::now()),
        }
        .insert(&tx)
        .await
        .map_err(|e| QueueError::Backend(format!("Failed to create failed job entry: {e}")))?;
        tx.commit().await.map_err(|e| {
            QueueError::Backend(format!("Failed to commit failed job transition: {e}"))
        })?;
        Ok(true)
    }

    async fn finish_leased(
        &self,
        mut metadata: JobMetadata,
        receipt: Vec<u8>,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        use job_entry::Column;
        let token =
            Uuid::from_slice(&receipt).map_err(|_| QueueError::JobNotFound(metadata.id.clone()))?;
        let id = metadata
            .id
            .parse::<i64>()
            .map_err(|_| QueueError::JobNotFound(metadata.id.clone()))?;
        let owned = Condition::all()
            .add(Column::Id.eq(id))
            .add(Column::Queue.eq(&metadata.queue))
            .add(lease_column(RESERVATION_TOKEN).eq(token.simple().to_string()))
            .add(lease_column(LEASE_EXPIRY).gt(Utc::now().timestamp_millis()));
        let finished = match outcome {
            JobOutcome::Completed => {
                job_entry::Entity::delete_many()
                    .filter(owned)
                    .exec(&self.db)
                    .await
                    .map_err(|e| {
                        QueueError::Backend(format!("Failed to complete leased job: {e}"))
                    })?
                    .rows_affected
                    != 0
            }
            JobOutcome::Failed(error) => {
                metadata.mark_error(error.clone());
                let payload = encode_metadata(&metadata)?;
                self.move_to_failed(metadata.queue, payload, owned, &error)
                    .await?
            }
            JobOutcome::Retry(error) => {
                if !metadata.can_retry() {
                    return Err(QueueError::JobFailed("Max retries exceeded".into()));
                }
                if metadata.release_after.is_none() {
                    metadata.mark_error(error);
                }
                self.schedule_retry(&mut metadata)?;
                job_entry::Entity::update_many()
                    .set(job_entry::ActiveModel {
                        payload: Set(encode_metadata(&metadata)?),
                        available_at: Set(metadata.execute_at.unwrap_or_else(Utc::now)),
                        reserved_at: Set(None),
                        ..Default::default()
                    })
                    .col_expr(Alias::new(RESERVATION_TOKEN), Expr::val(None::<String>))
                    .col_expr(Alias::new(LEASE_EXPIRY), Expr::val(None::<i64>))
                    .filter(owned)
                    .exec(&self.db)
                    .await
                    .map_err(|e| QueueError::Backend(format!("Failed to release leased job: {e}")))?
                    .rows_affected
                    != 0
            }
        };
        if !finished {
            return Err(QueueError::JobNotFound(id.to_string()));
        }
        Ok(())
    }

    fn validate_backoff(&self, metadata: &JobMetadata) -> QueueResult<()> {
        Self::validate_deadline(
            metadata,
            self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite,
        )
    }

    fn validate_deadline(metadata: &JobMetadata, sqlite: bool) -> QueueResult<()> {
        metadata.require_unrestricted_enqueue()?;
        let deadline = metadata.max_retry_deadline()?;
        // SQLite orders the built-in timestamp column as text. Expanded
        // years carry a leading '+' and would sort before today's dates.
        if sqlite
            && [deadline, metadata.execute_at]
                .into_iter()
                .flatten()
                .any(|at| at.year() > 9999)
        {
            return Err(QueueError::ConfigError(
                "SQLite retry backoff exceeds the supported four-digit year range".into(),
            ));
        }
        Ok(())
    }

    /// Insert a job using the caller's SeaORM transaction. Run a database
    /// worker on this database and use the same jobs schema as [Self::new].
    /// The returned row ID is provisional until the caller commits.
    pub async fn push_in(
        transaction: &DatabaseTransaction,
        metadata: JobMetadata,
    ) -> QueueResult<String> {
        crate::facade::validate_queue_name(&metadata.queue)?;
        Self::validate_deadline(
            &metadata,
            transaction.get_database_backend() == sea_orm::DatabaseBackend::Sqlite,
        )?;
        let result = queued_job(&metadata)?
            .insert(transaction)
            .await
            .map_err(|_| QueueError::Backend("Could not insert the transactional job".into()))?;
        Ok(result.id.to_string())
    }

    fn schedule_retry(&self, metadata: &mut JobMetadata) -> QueueResult<()> {
        self.validate_backoff(metadata)?;
        let attempt = metadata.attempts.saturating_add(1);
        let Some(mut at) = metadata.configured_retry_at(attempt)? else {
            return Ok(());
        };
        // The built-in MySQL table uses a whole-second TIMESTAMP. Rounding
        // up here also supports existing tables that truncate fractions.
        let fraction = at.timestamp_subsec_nanos();
        if self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite && at.year() > 9999 {
            return Err(QueueError::ConfigError(
                "SQLite retry deadline exceeds the supported range".into(),
            ));
        }
        if self.db.get_database_backend() == sea_orm::DatabaseBackend::MySql
            && fraction != 0
            && metadata
                .retry_backoff(attempt)
                .is_some_and(|delay| !delay.is_zero())
        {
            at = at
                .checked_add_signed(ChronoDuration::nanoseconds(i64::from(
                    1_000_000_000 - fraction,
                )))
                .ok_or_else(|| {
                    QueueError::ConfigError(
                        "Database retry deadline is outside the supported date range".into(),
                    )
                })?;
        }
        metadata.execute_at = Some(at);
        Ok(())
    }

    /// Prune old legacy reservations. Recovery-enabled queues retain leases for redelivery.
    pub async fn prune(&self, hours: i64) -> Result<u64, QueueError> {
        self.require_legacy_reservations()?;
        let cutoff = Utc::now() - ChronoDuration::hours(hours);

        let result = job_entry::Entity::delete_many()
            .filter(job_entry::Column::CreatedAt.lt(cutoff))
            .filter(job_entry::Column::ReservedAt.is_not_null())
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to prune jobs: {}", e)))?;

        Ok(result.rows_affected)
    }

    /// Get all failed jobs for this connection.
    pub async fn get_failed_jobs(&self) -> QueueResult<Vec<failed_job_entry::Model>> {
        self.list_failed(None).await
    }

    /// List failed jobs for this connection, optionally restricted to one queue.
    pub async fn list_failed(
        &self,
        queue: Option<&str>,
    ) -> QueueResult<Vec<failed_job_entry::Model>> {
        failed_job_entry::Entity::find()
            .filter(self.failed_scope(queue))
            .order_by_asc(failed_job_entry::Column::Id)
            .all(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to list failed jobs: {e}")))
    }

    /// Retry all decodable failed jobs for this connection.
    pub async fn retry_failed_jobs(&self) -> QueueResult<u64> {
        self.retry_failed(None, None).await
    }

    /// Move the selected failed jobs back to their queues in one transaction.
    ///
    /// ID and queue filters must both match when supplied. A replay gets a new
    /// active row ID and a fresh retry budget. Malformed payloads stay in the
    /// failed table. Concurrent calls can replay a failed row only once.
    pub async fn retry_failed(&self, id: Option<i64>, queue: Option<&str>) -> QueueResult<u64> {
        use failed_job_entry::Column;
        // Read the candidates before the write transaction. Claim each exact
        // row using a conditional DELETE as the first write, avoiding a SQLite
        // read-to-write upgrade when two operators choose the same set.
        let candidates = failed_job_entry::Entity::find()
            .filter(
                self.failed_scope(queue)
                    .add_option(id.map(|id| Column::Id.eq(id))),
            )
            .order_by_asc(Column::Id)
            .all(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to select failed jobs: {e}")))?;

        let tx =
            self.db.begin().await.map_err(|e| {
                QueueError::Backend(format!("Failed to start failed job replay: {e}"))
            })?;
        let mut count = 0;
        for failed in candidates {
            let Ok(mut metadata) = JobMetadata::from_bytes(failed.payload.as_bytes()) else {
                continue;
            };
            let removed = failed_job_entry::Entity::delete_many()
                .filter(self.failed_scope(Some(&failed.queue)))
                .filter(Column::Id.eq(failed.id))
                .filter(Column::Payload.eq(failed.payload))
                .filter(Column::FailedAt.eq(failed.failed_at))
                .exec(&tx)
                .await
                .map_err(|e| {
                    QueueError::Backend(format!("Failed to claim failed job for replay: {e}"))
                })?;
            if removed.rows_affected == 0 {
                continue;
            }

            metadata.queue = failed.queue;
            metadata.attempts = 0;
            metadata.execute_at = None;
            self.validate_backoff(&metadata)?;
            queued_job(&metadata)?
                .insert(&tx)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to enqueue replayed job: {e}")))?;
            count += 1;
        }
        tx.commit()
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to commit failed job replay: {e}")))?;
        Ok(count)
    }

    /// Delete failed rows for this connection, applying both optional filters.
    pub async fn flush_failed(
        &self,
        queue: Option<&str>,
        older_than_hours: Option<u32>,
    ) -> QueueResult<u64> {
        let cutoff = older_than_hours
            .map(|hours| {
                Utc::now()
                    .checked_sub_signed(ChronoDuration::hours(i64::from(hours)))
                    .ok_or_else(|| QueueError::ConfigError("Failed job age is out of range".into()))
            })
            .transpose()?;
        // One DELETE is atomic in an implicit database transaction.
        let result = failed_job_entry::Entity::delete_many()
            .filter(
                self.failed_scope(queue)
                    .add_option(cutoff.map(|cutoff| failed_job_entry::Column::FailedAt.lt(cutoff))),
            )
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to flush failed jobs: {e}")))?;
        Ok(result.rows_affected)
    }

    fn failed_scope(&self, queue: Option<&str>) -> Condition {
        use failed_job_entry::Column;
        Condition::all()
            .add(Column::Connection.eq(&self.connection_name))
            .add_option(queue.map(|queue| Column::Queue.eq(queue)))
    }
}

fn millis(duration: Duration) -> Option<i64> {
    i64::try_from(duration.as_nanos().div_ceil(1_000_000)).ok()
}

fn lease_column(name: &'static str) -> Expr {
    // SQLite can treat an unknown unqualified quoted identifier as a string.
    // Qualification ensures that a missing migration is reported immediately.
    Expr::col((Alias::new("jobs"), Alias::new(name)))
}

fn available_for_lease(now: DateTime<Utc>) -> Condition {
    use job_entry::Column;
    Condition::all().add(Column::AvailableAt.lte(now)).add(
        Condition::any()
            .add(
                Condition::all()
                    .add(Column::ReservedAt.is_null())
                    .add(lease_column(RESERVATION_TOKEN).is_null()),
            )
            .add(lease_column(LEASE_EXPIRY).lte(now.timestamp_millis())),
    )
}

fn job_generation(job: &job_entry::Model) -> Condition {
    use job_entry::Column;
    let reserved_at = match job.reserved_at {
        Some(at) => Column::ReservedAt.eq(at),
        None => Column::ReservedAt.is_null(),
    };
    Condition::all()
        .add(Column::Id.eq(job.id))
        .add(Column::Queue.eq(&job.queue))
        .add(Column::Attempts.eq(job.attempts))
        .add(reserved_at)
}

fn encode_metadata(metadata: &JobMetadata) -> QueueResult<String> {
    serde_json::to_string(metadata).map_err(|e| QueueError::SerializationError(e.to_string()))
}

#[cfg(feature = "after-commit")]
impl crate::Jobs {
    /// Insert a ready job into the active DB facade transaction. A worker
    /// can only see this row after the outermost transaction commits. The
    /// caller must propagate errors to roll back its business write.
    ///
    /// Uses the job's own queue name and the current database's `jobs` table.
    /// This deliberately bypasses the global driver registry, routes and
    /// forwarding. Configure a DatabaseQueue worker on the same database.
    pub fn dispatch_in_transaction<J: crate::Job>(job: J) -> QueueResult<String> {
        use rf_orm::DB;
        if DB::transaction_level() == 0 {
            return Err(QueueError::ConfigError(
                "An active DB facade transaction is required".into(),
            ));
        }
        let metadata = JobMetadata::new(&job)?;
        crate::facade::validate_queue_name(&metadata.queue)?;
        DatabaseQueue::validate_deadline(&metadata, DB::driver_name() == "sqlite")?;
        let payload = encode_metadata(&metadata)?;
        let result = if let Some(at) = metadata.execute_at {
            let timestamp = at
                .timestamp_millis()
                .saturating_add(i64::from(at.timestamp_subsec_nanos() % 1_000_000 != 0));
            let (sql, deadline) = match DB::driver_name() {
                "sqlite" => (
                    "INSERT INTO jobs (queue, payload, attempts, available_at, created_at) VALUES (?, ?, 0, ?, CURRENT_TIMESTAMP)",
                    at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, false).into(),
                ),
                "pgsql" => (
                    "INSERT INTO jobs (queue, payload, attempts, available_at, created_at) VALUES (?, ?, 0, to_timestamp(CAST(? AS BIGINT) / 1000.0), CURRENT_TIMESTAMP)",
                    timestamp.into(),
                ),
                "mysql" => (
                    "INSERT INTO jobs (queue, payload, attempts, available_at, created_at) VALUES (?, ?, 0, FROM_UNIXTIME(CEIL(? / 1000.0)), CURRENT_TIMESTAMP)",
                    timestamp.into(),
                ),
                _ => return Err(QueueError::ConfigError("Unsupported database for delayed transactional jobs".into())),
            };
            DB::insert(sql, &[metadata.queue.into(), payload.into(), deadline])
        } else {
            DB::insert(
                "INSERT INTO jobs (queue, payload, attempts, available_at, created_at) VALUES (?, ?, 0, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
                &[metadata.queue.into(), payload.into()],
            )
        };
        result
            .map(|id| id.to_string())
            .map_err(|_| QueueError::Backend("Could not insert the transactional job".into()))
    }
}

fn queued_job(metadata: &JobMetadata) -> QueueResult<job_entry::ActiveModel> {
    Ok(job_entry::ActiveModel {
        id: NotSet,
        queue: Set(metadata.queue.clone()),
        payload: Set(encode_metadata(metadata)?),
        attempts: Set(0),
        reserved_at: Set(None),
        available_at: Set(metadata.execute_at.unwrap_or_else(Utc::now)),
        created_at: Set(Utc::now()),
    })
}

#[async_trait]
impl Queue for DatabaseQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        self.validate_backoff(&metadata)?;
        let result = queued_job(&metadata)?
            .insert(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to push job: {}", e)))?;

        Ok(result.id.to_string())
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        self.require_legacy_reservations()?;
        loop {
            let now = Utc::now();
            let job = job_entry::Entity::find()
                .filter(job_entry::Column::Queue.eq(queue))
                .filter(job_entry::Column::ReservedAt.is_null())
                .filter(job_entry::Column::AvailableAt.lte(now))
                .order_by_asc(job_entry::Column::Id)
                .one(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to find job: {e}")))?;
            let Some(job) = job else {
                return Ok(None);
            };

            let attempts = job.attempts.checked_add(1).ok_or_else(|| {
                QueueError::Backend(format!("Attempt count overflow for job {}", job.id))
            })?;

            // The selected row may have been claimed or released by another
            // worker while this call was waiting for a connection.
            let claimed = job_entry::Entity::update_many()
                .set(job_entry::ActiveModel {
                    reserved_at: Set(Some(now)),
                    attempts: Set(attempts),
                    ..Default::default()
                })
                .filter(job_entry::Column::Id.eq(job.id))
                .filter(job_entry::Column::ReservedAt.is_null())
                .filter(job_entry::Column::Attempts.eq(job.attempts))
                .filter(job_entry::Column::AvailableAt.lte(now))
                .exec(&self.db)
                .await
                .map_err(|e| QueueError::Backend(format!("Failed to reserve job: {e}")))?;

            if claimed.rows_affected == 1 {
                let mut metadata = JobMetadata::from_bytes(job.payload.as_bytes())?;
                if metadata.dispatch_id.is_none() {
                    metadata.dispatch_id = Some(metadata.id.clone());
                }
                metadata.id = job.id.to_string();
                metadata.attempts = job.attempts as u32;
                return Ok(Some(metadata));
            }
        }
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        if let Some(timeout) = self.reservation_timeout {
            self.reserve_leased(queue, timeout).await
        } else {
            self.reserve(queue)
                .await
                .map(|job| job.map(JobReservation::from))
        }
    }

    async fn finish_job(
        &self,
        mut reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        if let Some(backend) = reservation.backend.take() {
            return backend.finish_job(reservation, outcome).await;
        }
        match (self.reservation_timeout, reservation.receipt) {
            (Some(_), Some(receipt)) => {
                self.finish_leased(reservation.metadata, receipt, outcome)
                    .await
            }
            (None, None) => outcome.apply(self, reservation.metadata).await,
            _ => Err(QueueError::ConfigError(
                "Job receipt does not match the database reservation mode".into(),
            )),
        }
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        self.require_legacy_reservations()?;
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
        self.require_legacy_reservations()?;
        let id: i64 = job_id
            .parse()
            .map_err(|e| QueueError::Backend(format!("Invalid job ID: {}", e)))?;

        // Get the job
        let job = job_entry::Entity::find_by_id(id)
            .one(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to find job: {}", e)))?
            .ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;

        let selected = job_generation(&job);
        if !self
            .move_to_failed(job.queue, job.payload, selected, error)
            .await?
        {
            return Err(QueueError::JobNotFound(job_id.to_string()));
        }
        Ok(())
    }

    async fn retry(&self, mut metadata: JobMetadata) -> QueueResult<()> {
        self.require_legacy_reservations()?;
        if !metadata.can_retry() {
            return Err(QueueError::JobFailed("Max retries exceeded".to_string()));
        }

        self.schedule_retry(&mut metadata)?;

        let Ok(id) = metadata.id.parse::<i64>() else {
            // Fresh metadata has a UUID until the database assigns a row ID.
            self.push(metadata).await?;
            return Ok(());
        };

        let attempts = i32::try_from(metadata.attempts)
            .ok()
            .and_then(|attempts| attempts.checked_add(1))
            .ok_or_else(|| QueueError::Backend(format!("Attempt count overflow for job {id}")))?;
        let payload = String::from_utf8(metadata.to_bytes()?)
            .map_err(|e| QueueError::SerializationError(e.to_string()))?;

        // reserve already incremented the stored attempt count. Release this
        // reservation in place so the next reservation observes that count.
        job_entry::Entity::update_many()
            .set(job_entry::ActiveModel {
                payload: Set(payload),
                available_at: Set(metadata.execute_at.unwrap_or_else(Utc::now)),
                reserved_at: Set(None),
                ..Default::default()
            })
            .filter(job_entry::Column::Id.eq(id))
            .filter(job_entry::Column::Queue.eq(&metadata.queue))
            .filter(job_entry::Column::Attempts.eq(attempts))
            .filter(job_entry::Column::ReservedAt.is_not_null())
            .exec(&self.db)
            .await
            .map_err(|e| QueueError::Backend(format!("Failed to release job for retry: {e}")))?;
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

    async fn pending_size(&self, queue: &str) -> QueueResult<usize> {
        use job_entry::Column;
        let count = job_entry::Entity::find()
            .filter(Column::Queue.eq(queue))
            .filter(Column::ReservedAt.is_null())
            .filter(Column::AvailableAt.lte(Utc::now()))
            .count(&self.db)
            .await
            .map_err(|_| QueueError::Backend("Could not count queue entries".into()))?;
        usize::try_from(count)
            .map_err(|_| QueueError::Backend("Queue count outside supported range".into()))
    }

    async fn delayed_size(&self, queue: &str) -> QueueResult<usize> {
        use job_entry::Column;
        let count = job_entry::Entity::find()
            .filter(Column::Queue.eq(queue))
            .filter(Column::ReservedAt.is_null())
            .filter(Column::AvailableAt.gt(Utc::now()))
            .count(&self.db)
            .await
            .map_err(|_| QueueError::Backend("Could not count queue entries".into()))?;
        usize::try_from(count)
            .map_err(|_| QueueError::Backend("Queue count outside supported range".into()))
    }

    async fn reserved_size(&self, queue: &str) -> QueueResult<usize> {
        use job_entry::Column;
        let count = job_entry::Entity::find()
            .filter(Column::Queue.eq(queue))
            .filter(Column::ReservedAt.is_not_null())
            .count(&self.db)
            .await
            .map_err(|_| QueueError::Backend("Could not count queue entries".into()))?;
        usize::try_from(count)
            .map_err(|_| QueueError::Backend("Queue count outside supported range".into()))
    }

    async fn creation_time_of_oldest_pending_job(
        &self,
        queue: &str,
    ) -> QueueResult<Option<chrono::DateTime<chrono::Utc>>> {
        use job_entry::Column;
        use sea_orm::QuerySelect;
        job_entry::Entity::find()
            .filter(Column::Queue.eq(queue))
            .filter(Column::ReservedAt.is_null())
            .filter(Column::AvailableAt.lte(Utc::now()))
            .order_by_asc(Column::CreatedAt)
            .order_by_asc(Column::Id)
            .select_only()
            .column(Column::CreatedAt)
            .into_tuple::<DateTime<Utc>>()
            .one(&self.db)
            .await
            .map_err(|_| QueueError::Backend("Could not read oldest pending job".into()))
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

/// Migration for existing or newly created `jobs` tables using reservation recovery.
///
/// Run these statements once after [`get_migration_sql`] or equivalent table
/// creation. PostgreSQL and SQLite can apply them in a migration transaction.
/// MySQL DDL commits implicitly. After stopping legacy workers, reconcile any
/// jobs still carrying a legacy reservation. Ready rows receive leases on the
/// next claim. Keep the columns when rolling back and drain leased workers
/// before starting legacy consumers.
pub fn get_reservation_migration_sql() -> &'static str {
    r#"
ALTER TABLE jobs ADD COLUMN reservation_token VARCHAR(32);
ALTER TABLE jobs ADD COLUMN reservation_expires_at_ms BIGINT;
CREATE INDEX idx_jobs_queue_lease_expiry ON jobs(queue, reservation_expires_at_ms);
"#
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
        db.execute_raw(db.get_database_backend().build(&jobs_stmt))
            .await
            .expect("Failed to create jobs table");

        let failed_stmt = schema.create_table_from_entity(failed_job_entry::Entity);
        db.execute_raw(db.get_database_backend().build(&failed_stmt))
            .await
            .expect("Failed to create failed_jobs table");

        db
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
        assert_eq!(reserved_metadata.attempts, 0);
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
        queue.fail(&reserved.id, "Test error").await.unwrap();

        // Verify job is in failed_jobs
        let failed_jobs = queue.get_failed_jobs().await.unwrap();
        assert_eq!(failed_jobs.len(), 1);
    }
    #[tokio::test]
    async fn test_database_queue_concurrent_reservation_claims_job_once() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db, "test".to_string());
        let id = queue
            .push(
                JobMetadata::new(&TestJob {
                    data: "only once".into(),
                })
                .unwrap(),
            )
            .await
            .unwrap();

        let outcomes = futures::future::join_all((0..12).map(|_| queue.reserve("default"))).await;
        let ids: Vec<_> = outcomes
            .into_iter()
            .filter_map(|job| job.unwrap().map(|job| job.id))
            .collect();
        assert_eq!(ids, [id]);
    }

    #[tokio::test]
    async fn test_database_queue_retry_preserves_id_attempts_and_payload() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".to_string());
        let mut metadata = JobMetadata::new(&TestJob {
            data: "retry".into(),
        })
        .unwrap();
        metadata.max_retries = 1;
        let id = queue.push(metadata).await.unwrap();
        let mut reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.attempts, 0);
        reserved.mark_error("retry after failure".into());

        let (first, second) = tokio::join!(queue.retry(reserved.clone()), queue.retry(reserved));
        first.unwrap();
        second.unwrap();
        assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 1);
        let retried = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(retried.id, id);
        assert_eq!(retried.attempts, 1);
        assert_eq!(retried.last_error.as_deref(), Some("retry after failure"));
        assert_eq!(retried.deserialize::<TestJob>().unwrap().data, "retry");
        assert!(matches!(
            queue.retry(retried).await,
            Err(QueueError::JobFailed(_))
        ));
        queue.complete(&id).await.unwrap();
        assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn test_database_queue_failure_transition_rolls_back() {
        let db = setup_test_db().await;
        let queue = DatabaseQueue::new(db.clone(), "test".to_string());
        let id = queue
            .push(
                JobMetadata::new(&TestJob {
                    data: "failure".into(),
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let reserved = queue.reserve("default").await.unwrap().unwrap();
        assert_eq!(reserved.id, id);

        db.execute_unprepared(
            "CREATE TRIGGER block_job_delete BEFORE DELETE ON jobs \
             BEGIN SELECT RAISE(ABORT, 'delete rejected'); END",
        )
        .await
        .unwrap();
        assert!(matches!(
            queue.fail(&id, "failure").await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 0);
        db.execute_unprepared("DROP TRIGGER block_job_delete")
            .await
            .unwrap();

        db.execute_unprepared(
            "CREATE TRIGGER block_failed_job_insert BEFORE INSERT ON failed_jobs \
             BEGIN SELECT RAISE(ABORT, 'insert rejected'); END",
        )
        .await
        .unwrap();
        assert!(matches!(
            queue.fail(&id, "failure").await,
            Err(QueueError::Backend(_))
        ));
        assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 1);
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 0);
        db.execute_unprepared("DROP TRIGGER block_failed_job_insert")
            .await
            .unwrap();

        let (a, b) = tokio::join!(queue.fail(&id, "failure"), queue.fail(&id, "failure"));
        assert!(matches!(
            (&a, &b),
            (Ok(()), Err(QueueError::JobNotFound(_))) | (Err(QueueError::JobNotFound(_)), Ok(()))
        ));
        assert_eq!(job_entry::Entity::find().count(&db).await.unwrap(), 0);
        assert_eq!(queue.get_failed_jobs().await.unwrap().len(), 1);
    }
    #[tokio::test]
    #[ignore = "requires an empty PostgreSQL test database via RF_QUEUE_TEST_POSTGRES_URL"]
    async fn test_postgres_queue_reservation_retry_and_failure() {
        let url =
            std::env::var("RF_QUEUE_TEST_POSTGRES_URL").expect("PostgreSQL test service required");
        let db = Database::connect(&url).await.unwrap();
        db.execute_unprepared(get_migration_sql("postgres"))
            .await
            .unwrap();
        let queue = DatabaseQueue::new(db.clone(), "postgres-test".to_string());
        let queue_name = format!("test-{}", uuid::Uuid::new_v4());
        let mut metadata = JobMetadata::new(&TestJob {
            data: "postgres".into(),
        })
        .unwrap();
        metadata.queue = queue_name.clone();
        metadata.execute_at = Some(Utc::now() + ChronoDuration::hours(1));
        let id = queue.push(metadata).await.unwrap();
        assert!(queue.reserve(&queue_name).await.unwrap().is_none());

        job_entry::Entity::update_many()
            .set(job_entry::ActiveModel {
                available_at: Set(Utc::now()),
                ..Default::default()
            })
            .filter(job_entry::Column::Id.eq(id.parse::<i64>().unwrap()))
            .exec(&db)
            .await
            .unwrap();

        let outcomes = futures::future::join_all((0..12).map(|_| queue.reserve(&queue_name))).await;
        let mut claimed = outcomes.into_iter().filter_map(|result| result.unwrap());
        let mut reserved = claimed.next().expect("one worker claimed the due job");
        assert!(claimed.next().is_none());
        assert_eq!(reserved.id, id);
        assert_eq!(reserved.attempts, 0);

        reserved.execute_at = None;
        reserved.mark_error("transient".into());
        queue.retry(reserved).await.unwrap();
        let reserved = queue.reserve(&queue_name).await.unwrap().unwrap();
        assert_eq!(reserved.id, id);
        assert_eq!(reserved.attempts, 1);
        assert_eq!(reserved.last_error.as_deref(), Some("transient"));
        assert_eq!(reserved.deserialize::<TestJob>().unwrap().data, "postgres");

        queue.fail(&id, "terminal").await.unwrap();
        let failed: Vec<_> = queue
            .get_failed_jobs()
            .await
            .unwrap()
            .into_iter()
            .filter(|job| job.queue == queue_name)
            .collect();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].exception, "terminal");
        assert!(queue.reserve(&queue_name).await.unwrap().is_none());

        let new_job = JobMetadata::new(&TestJob {
            data: "completion".into(),
        })
        .unwrap();
        let completed_id = queue.push(new_job).await.unwrap();
        assert_eq!(
            queue.reserve("default").await.unwrap().unwrap().id,
            completed_id
        );
        queue.complete(&completed_id).await.unwrap();
        assert!(
            job_entry::Entity::find_by_id(completed_id.parse::<i64>().unwrap())
                .one(&db)
                .await
                .unwrap()
                .is_none()
        );
        failed_job_entry::Entity::delete_by_id(failed[0].id)
            .exec(&db)
            .await
            .unwrap();
    }
}
