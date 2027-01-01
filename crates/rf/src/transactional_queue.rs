//! Durable queues that participate in the DB facade's current transaction.
use crate::DB;
use rf_queue::{Job, JobMetadata, Queue, QueueError, QueueResult};
use serde_json::Value;

/// A durable, at-least-once queue on the database selected by [`DB`].
///
/// Call [`Self::migrate`] at startup and share this driver with [`crate::Jobs`]
/// and the worker. Inside [`DB::transaction`], use [`Self::enqueue`] on the
/// same thread. Its insert commits or rolls back with your other changes.
/// Outside a transaction use [`crate::Jobs::dispatch`] for nonblocking dispatch.
///
/// A reservation is valid for the job timeout plus 30 seconds. When a worker
/// stops responding, another worker can take over after that deadline. Each
/// reservation counts as an attempt. Handlers must tolerate repeated delivery.
///
/// [`Queue::push`] returns a stable job ID. The metadata returned by
/// [`Queue::reserve`] carries an opaque receipt in its `id` field. Pass that
/// receipt to `complete`, `fail` or `retry` to acknowledge only your reservation.
/// [`Queue::failed`] returns the original job IDs. [`Queue::size`] includes
/// delayed and reserved work. [`Queue::clear`] only removes unreserved work.
#[derive(Clone, Copy, Debug, Default)]
pub struct TransactionalQueue;

#[rf_macros::script_facade]
impl TransactionalQueue {
    /// Create the queue table and lookup index on SQLite or PostgreSQL.
    pub fn migrate() -> Result<(), String> {
        DB::statement(
            "CREATE TABLE IF NOT EXISTS rf_queue_jobs (
                id TEXT PRIMARY KEY NOT NULL,
                queue_name TEXT NOT NULL,
                payload TEXT NOT NULL,
                priority BIGINT NOT NULL,
                available_at BIGINT NOT NULL,
                lease_ms BIGINT NOT NULL,
                attempts BIGINT NOT NULL DEFAULT 0,
                max_attempts BIGINT NOT NULL,
                receipt TEXT UNIQUE,
                last_error TEXT,
                failed_at BIGINT
            );
            CREATE INDEX IF NOT EXISTS rf_queue_ready
                ON rf_queue_jobs (queue_name, available_at) WHERE failed_at IS NULL",
        )?;
        Ok(())
    }

    /// Insert a job synchronously, using any active facade transaction.
    /// Propagate errors with `?` so the enclosing transaction rolls back.
    pub fn enqueue<J: Job>(job: J) -> Result<String, String> {
        Self::insert(JobMetadata::new(&job).map_err(|error| error.to_string())?)
    }

    fn insert(job: JobMetadata) -> Result<String, String> {
        let payload = serde_json::to_string(&job).map_err(|error| error.to_string())?;
        let lease = job
            .timeout_secs
            .max(1)
            .checked_add(30)
            .and_then(|seconds| seconds.checked_mul(1000))
            .and_then(|millis| i64::try_from(millis).ok())
            .filter(|&millis| millis <= i64::MAX / 2)
            .ok_or("Job timeout is too large")?;
        // Use the database clock for immediate work, including across hosts.
        let available = job.execute_at.map_or(0, |time| {
            time.unix_timestamp_nanos().div_euclid(1_000_000) as i64
        });
        // DB::insert expects a generated integer ID. The queue supplies its own.
        let inserted = DB::update(
            &format!(
                "INSERT INTO rf_queue_jobs
             (id, queue_name, payload, priority, available_at, lease_ms, attempts, max_attempts)
             VALUES (?, ?, ?, ?, COALESCE(NULLIF(?, CAST(0 AS BIGINT)), {}), ?, ?, ?)",
                Self::clock()
            ),
            &[
                job.id.clone().into(),
                job.queue.into(),
                payload.into(),
                job.priority.into(),
                available.into(),
                lease.into(),
                job.attempts.into(),
                job.max_retries.max(1).into(),
            ],
        )?;
        if inserted != 1 {
            return Err("The database did not insert the queue job".into());
        }
        Ok(job.id)
    }

    /// Make a failed job available again after resolving the underlying error.
    /// Returns false for unknown IDs or jobs that are pending or reserved.
    /// Only retry a job if repeating its side effects is safe.
    pub fn retry_failed(id: &str) -> Result<bool, String> {
        DB::update(
            &format!(
                "UPDATE rf_queue_jobs SET failed_at = NULL, last_error = NULL, attempts = 0,
                 available_at = {} WHERE id = ? AND failed_at IS NOT NULL",
                Self::clock()
            ),
            &[id.into()],
        )
        .map(|rows| rows == 1)
    }

    fn clock() -> &'static str {
        if DB::connection_name().starts_with("postgres") {
            "CAST(EXTRACT(EPOCH FROM statement_timestamp()) * 1000 AS BIGINT)"
        } else {
            "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)"
        }
    }

    fn decode(row: &Value) -> Result<JobMetadata, String> {
        let mut job: JobMetadata =
            serde_json::from_str(row["payload"].as_str().ok_or("Missing job payload")?)
                .map_err(|error| error.to_string())?;
        job.attempts = row["attempts"]
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or("Invalid job attempt count")?;
        job.last_error = row["last_error"].as_str().map(str::to_owned);
        if let Some(receipt) = row["receipt"].as_str() {
            job.id = receipt.to_string();
        }
        Ok(job)
    }

    fn claim(queue: String) -> Result<Option<JobMetadata>, String> {
        let (lock, nonce) = if DB::connection_name().starts_with("postgres") {
            (
                "FOR UPDATE SKIP LOCKED",
                "CAST(pg_catalog.gen_random_uuid() AS TEXT)",
            )
        } else {
            ("", "lower(hex(randomblob(16)))")
        };
        let now = Self::clock();
        // One atomic update, including recovery after a crash. Final expired
        // reservations become failed rows without invoking the handler again.
        let sql = format!("UPDATE rf_queue_jobs SET
                receipt = CASE WHEN attempts < max_attempts THEN id || ':' || {nonce} END,
                available_at = {now} + lease_ms,
                failed_at = CASE WHEN attempts >= max_attempts THEN {now} END,
                last_error = CASE WHEN receipt IS NOT NULL THEN 'Reservation expired' ELSE last_error END,
                attempts = CASE WHEN attempts < max_attempts THEN attempts + 1 ELSE attempts END
              WHERE id = (
                SELECT id FROM rf_queue_jobs
                WHERE queue_name = ? AND failed_at IS NULL AND available_at <= {now}
                ORDER BY priority DESC, available_at, id LIMIT 1 {lock}
              ) RETURNING payload, receipt, attempts, last_error");
        let params = [queue.into()];
        loop {
            let rows = DB::select(&sql, &params)?;
            let Some(row) = rows.first() else {
                return Ok(None);
            };
            if !row["receipt"].is_null() {
                return Self::decode(row).map(Some);
            }
            // An expired final attempt went to the failed list. Continue
            // polling so ready jobs behind it are visible to work_once.
        }
    }

    fn acknowledge(sql: &str, params: &[Value]) -> Result<(), String> {
        if DB::update(sql, params)? == 1 {
            Ok(())
        } else {
            Err("Queue reservation no longer belongs to this worker".into())
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> QueueResult<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| QueueError::WorkerError(error.to_string()))?
        .map_err(QueueError::BackendError)
}

#[rf_queue::async_trait::async_trait]
impl Queue for TransactionalQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        blocking(move || Self::insert(metadata)).await
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        let queue = queue.to_owned();
        blocking(move || Self::claim(queue)).await
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        let receipt = job_id.to_owned();
        blocking(move || {
            Self::acknowledge(
                "DELETE FROM rf_queue_jobs WHERE receipt = ?",
                &[receipt.into()],
            )
        })
        .await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        let (receipt, error) = (job_id.to_owned(), error.to_owned());
        blocking(move || {
            Self::acknowledge(
                &format!(
                    "UPDATE rf_queue_jobs SET receipt = NULL, failed_at = {}, last_error = ?
                      WHERE receipt = ?",
                    Self::clock()
                ),
                &[error.into(), receipt.into()],
            )
        })
        .await
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        // Exponential backoff from 1s to 64s. Keep the original payload.
        let delay = 1000_i64 << metadata.attempts.saturating_sub(1).min(6);
        blocking(move || {
            Self::acknowledge(
                &format!(
                    "UPDATE rf_queue_jobs SET receipt = NULL, available_at = {} + ?, last_error = ?
                      WHERE receipt = ? AND attempts < max_attempts",
                    Self::clock()
                ),
                &[
                    delay.into(),
                    metadata.last_error.unwrap_or_default().into(),
                    metadata.id.into(),
                ],
            )
        })
        .await
    }

    async fn failed(&self) -> QueueResult<Vec<JobMetadata>> {
        blocking(|| {
            DB::select(
                "SELECT payload, receipt, attempts, last_error FROM rf_queue_jobs
             WHERE failed_at IS NOT NULL ORDER BY failed_at, id",
                &[],
            )?
            .iter()
            .map(Self::decode)
            .collect()
        })
        .await
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        let queue = queue.to_owned();
        blocking(move || {
            let rows = DB::select(
                "SELECT COUNT(*) AS n FROM rf_queue_jobs WHERE queue_name = ? AND failed_at IS NULL",
                &[queue.into()],
            )?;
            rows.first().and_then(|row| row["n"].as_u64())
                .and_then(|count| usize::try_from(count).ok()).ok_or_else(|| "Invalid queue size".into())
        }).await
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        let queue = queue.to_owned();
        blocking(move || DB::delete(
            "DELETE FROM rf_queue_jobs WHERE queue_name = ? AND receipt IS NULL AND failed_at IS NULL",
            &[queue.into()],
        ).map(|_| ())).await
    }
}
