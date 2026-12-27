//! Job trait and types

use crate::error::{QueueError, QueueResult};
use crate::queue::Queue;
use crate::EnqueuePolicy;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

/// Job trait for queue jobs
///
/// Implement this trait to create custom jobs that can be dispatched to the queue.
///
/// # Example
///
/// ```
/// use rf_queue::{Job, QueueError};
/// use async_trait::async_trait;
/// use serde::{Serialize, Deserialize};
///
/// #[derive(Serialize, Deserialize)]
/// struct SendEmailJob {
///     to: String,
///     subject: String,
///     body: String,
/// }
///
/// #[async_trait]
/// impl Job for SendEmailJob {
///     async fn handle(&self) -> Result<(), QueueError> {
///         // Send email logic here
///         println!("Sending email to {}", self.to);
///         Ok(())
///     }
///
///     fn job_type(&self) -> &'static str {
///         "send_email"
///     }
/// }
/// ```
#[async_trait]
pub trait Job: Send + Sync + Serialize + for<'de> Deserialize<'de> {
    /// Execute the job
    async fn handle(&self) -> Result<(), QueueError>;

    /// Serialize the durable payload. Derived jobs can remove eager relation
    /// paths first when configured with `without_relations`.
    fn serialize_payload(&self) -> QueueResult<Vec<u8>> {
        serialize_job_payload(self)
    }

    /// Acknowledge delivery when a requested model no longer exists or is
    /// outside the worker's authorized query scope.
    fn delete_when_missing_models(&self) -> bool {
        false
    }

    /// Get the job type identifier
    fn job_type(&self) -> &'static str;

    /// Maximum number of retry attempts
    fn max_retries(&self) -> u32 {
        3
    }

    /// A total attempt budget. Zero allows up to the largest supported count.
    /// `None` keeps the queue driver's existing retries policy.
    fn tries(&self) -> Option<u32> {
        None
    }

    /// Maximum number of unhandled errors independently of the attempt budget.
    fn max_exceptions(&self) -> Option<u32> {
        None
    }

    /// Include attempts interrupted by process termination in the exception budget.
    fn count_crashes_as_exceptions(&self) -> bool {
        false
    }

    /// Relative retry deadline, measured from dispatch.
    fn retry_for(&self) -> Option<Duration> {
        None
    }

    /// Absolute retry deadline. Takes precedence over a relative deadline.
    fn retry_until(&self) -> Option<time::OffsetDateTime> {
        None
    }

    /// Default delay applied when no dispatch-time delay overrides it.
    fn dispatch_delay(&self) -> Duration {
        Duration::ZERO
    }

    /// Suppress concurrent dispatches of the same concrete job type and key.
    fn unique_for(&self) -> Option<Duration> {
        None
    }

    /// Distinguish unique jobs by a stable domain identifier.
    fn unique_id(&self) -> Option<String> {
        None
    }

    /// Permit new unique jobs once this one starts processing.
    fn unique_until_processing(&self) -> bool {
        false
    }

    /// Delay execution until no newer job of this type and key supersedes it.
    fn debounce_for(&self) -> Option<Duration> {
        None
    }

    /// Distinguish unrelated debounce groups with a stable domain identifier.
    fn debounce_id(&self) -> Option<String> {
        None
    }

    /// Retry delays in seconds, starting with the first retry.
    ///
    /// The final delay repeats for subsequent retries. An empty sequence uses
    /// the queue driver's default delay.
    fn backoff(&self) -> Vec<u64> {
        Vec::new()
    }

    /// Timeout for job execution
    fn timeout(&self) -> Duration {
        Duration::from_secs(60)
    }

    /// Whether a worker deadline immediately fails this job, even if retries remain.
    fn fail_on_timeout(&self) -> bool {
        false
    }

    /// Connection selected by handle-free dispatch, ahead of default routes.
    fn connection(&self) -> Option<&str> {
        None
    }

    /// Queue name (default: "default")
    fn queue(&self) -> &str {
        "default"
    }

    /// Groups used by the global facade when this type has no concrete route.
    fn routing_groups(&self) -> &'static [&'static str] {
        &[]
    }

    /// Message group for queue drivers that support ordered groups.
    fn message_group(&self) -> Option<&str> {
        None
    }

    /// Stable provider deduplication key for the current job.
    fn deduplication_id(&self) -> Option<String> {
        None
    }

    /// Job priority (higher = more important)
    fn priority(&self) -> i32 {
        0
    }

    /// Ergonomically dispatch this job onto a queue.
    ///
    /// This is the concise form envisioned as `SendInvoice { .. }.dispatch(&queue)`:
    /// it serializes the job into a [`JobMetadata`] and enqueues it. A [`Worker`]
    /// registered for this job type (see [`Worker::register`]) will later dequeue
    /// and execute [`Job::handle`].
    ///
    /// [`Worker`]: crate::worker::Worker
    /// [`Worker::register`]: crate::worker::Worker::register
    async fn dispatch(&self, queue: &Arc<dyn Queue>) -> Result<String, QueueError>
    where
        Self: Sized,
    {
        let metadata = JobMetadata::new(self)?;
        queue.push(metadata).await
    }

    /// Ergonomically dispatch this job onto the **process-global default queue**
    /// with no queue handle threaded through the call site.
    ///
    /// This is the concise, handle-free form envisioned as
    /// `SendInvoice { .. }.dispatch_now()`. The default queue is configured once
    /// at boot with [`set_default_queue`](crate::set_default_queue) /
    /// [`Jobs::set_queue`](crate::Jobs::set_queue) (until then it is an in-memory
    /// queue).
    ///
    /// This blocks the caller while a bridge runtime enqueues the job. In an
    /// async runtime, use [`crate::Jobs::dispatch_async`] to keep the backend's
    /// pool maintenance and other tasks running.
    fn dispatch_now(&self) -> Result<String, QueueError>
    where
        Self: Sized,
    {
        let metadata = JobMetadata::new(self)?;
        crate::facade::push_to_default(metadata, self.routing_groups(), self.connection())
    }

    /// Queue this job when the current DB facade transaction commits.
    /// Check the receipt after the transaction returns.
    #[cfg(feature = "after-commit")]
    fn dispatch_after_commit(&self) -> Result<crate::CommitDispatch, QueueError>
    where
        Self: Sized,
    {
        crate::after_commit::schedule(self)
    }
}

/// The user-authored execution body of a job, used with `#[derive(Job)]`.
///
/// The full [`Job`] trait is mostly mechanical: `job_type()` is the type name,
/// and `queue`/`max_retries`/`timeout`/`priority` are configuration with sane
/// defaults. The only part that genuinely needs a user body is [`Job::handle`].
///
/// `#[derive(Job)]` generates the entire [`Job`] impl for you — deriving
/// `job_type` from the struct name and reading `queue`/`retries`/`timeout`/
/// `priority` from a terse `#[job(..)]` attribute — and delegates the body to
/// this trait. You therefore only write the one method that matters:
///
/// ```
/// use rf_queue::{Job, JobHandler, QueueError};
/// use async_trait::async_trait;
/// use serde::{Serialize, Deserialize};
///
/// #[derive(Serialize, Deserialize, Job)]
/// #[job(queue = "emails", retries = 5)]
/// struct SendEmail { to: String }
///
/// #[async_trait]
/// impl JobHandler for SendEmail {
///     async fn handle(&self) -> Result<(), QueueError> {
///         println!("emailing {}", self.to);
///         Ok(())
///     }
/// }
///
/// // The derive wired the rest: job_type == "SendEmail", queue == "emails",
/// // max_retries == 5, and dispatch_now()/Worker::register still work.
/// assert_eq!(SendEmail { to: "a@b.c".into() }.job_type(), "SendEmail");
/// assert_eq!(SendEmail { to: "a@b.c".into() }.queue(), "emails");
/// ```
#[async_trait]
pub trait JobHandler: Send + Sync {
    /// Execute the job body. This is the only method you implement by hand when
    /// using `#[derive(Job)]`; the derive supplies the rest of [`Job`].
    async fn handle(&self) -> Result<(), QueueError>;
}

/// Job metadata stored in queue
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobMetadata {
    /// Unique job ID
    pub id: String,

    /// Original job ID when the driver exposes a separate receipt ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_id: Option<String>,

    /// Job type identifier
    pub job_type: String,

    /// Concrete Rust type key used to route the job to a worker handler.
    ///
    /// This is the stable `std::any::type_name::<J>()` of the dispatched job,
    /// which is how [`Worker::register`]/[`Worker::handle`] key their handlers.
    /// It is distinct from [`Self::job_type`] (a user-facing label that may
    /// collide across types). Defaults to empty for payloads serialized before
    /// this field existed, in which case the worker falls back to `job_type`.
    ///
    /// [`Worker::register`]: crate::worker::Worker::register
    /// [`Worker::handle`]: crate::worker::Worker::handle
    #[serde(default)]
    pub handler_key: String,

    /// Optional request correlation. Legacy jobs have no trace ID.
    /// Never use this value to authenticate a job or select a tenant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<uuid::Uuid>,

    /// Opt-in diagnostic scalars. Never infer user permissions from metadata.
    #[serde(default, skip_serializing_if = "rf_core::ContextSnapshot::is_empty")]
    pub context: rf_core::ContextSnapshot,

    /// Serialized job data
    pub data: Vec<u8>,

    /// Queue name
    pub queue: String,

    /// Number of attempts made
    pub attempts: u32,

    /// Maximum retry attempts
    pub max_retries: u32,

    /// Total attempt limit when explicitly declared by the job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,

    /// Maximum number of unhandled exceptions, regardless of total attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_exceptions: Option<u32>,

    /// Include previous attempts with a start marker but no recorded outcome.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub count_crashes_as_exceptions: bool,

    /// Explicit retry delays in seconds. Empty uses the queue driver's default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backoff_secs: Vec<u64>,

    /// Optional uniqueness or debounce policy enforced atomically at enqueue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enqueue_policy: Option<EnqueuePolicy>,

    /// Provider message group. Older jobs fall back to the queue default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_group: Option<String>,

    /// Provider deduplication ID. Older jobs fall back to their logical ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deduplication_id: Option<String>,

    /// Job priority
    pub priority: i32,

    /// Timeout in seconds
    pub timeout_secs: u64,

    /// Treat a worker timeout as terminal without using the retry budget.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_on_timeout: bool,

    /// Acknowledge jobs whose authorized model restoration reports a missing row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_when_missing_models: bool,

    /// Absolute retry deadline, shared by all deliveries of this job.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "utc_rfc3339::option"
    )]
    pub retry_until: Option<time::OffsetDateTime>,

    /// One-delivery override used by `Queue::release_job`.
    #[doc(hidden)]
    #[serde(skip)]
    pub release_after: Option<Duration>,

    /// When the job was created
    #[serde(with = "utc_rfc3339")]
    pub created_at: time::OffsetDateTime,

    /// When the job should be executed (for delayed jobs)
    #[serde(default, with = "utc_rfc3339::option")]
    pub execute_at: Option<time::OffsetDateTime>,

    /// Last error message
    pub last_error: Option<String>,
}

impl JobMetadata {
    /// Create new job metadata
    pub fn new<J: Job>(job: &J) -> Result<Self, QueueError> {
        let data = job.serialize_payload()?;

        let created_at = time::OffsetDateTime::now_utc();
        let retry_until = match job.retry_until() {
            Some(deadline) => Some(deadline),
            None => job
                .retry_for()
                .map(|duration| checked_deadline(created_at, duration))
                .transpose()?,
        };
        let tries = job.tries();
        let max_attempts = tries.filter(|count| *count > 0 && retry_until.is_none());
        let backend_budget = match (tries, retry_until) {
            (Some(0), _) | (_, Some(_)) => u32::MAX,
            (Some(tries), None) => tries,
            (None, None) => job.max_retries(),
        };
        let delay = job.dispatch_delay();
        let execute_at = (!delay.is_zero())
            .then(|| checked_deadline(created_at, delay))
            .transpose()?;

        let enqueue_policy = match (job.unique_for(), job.debounce_for()) {
            (Some(_), Some(_)) => {
                return Err(QueueError::ConfigError(
                    "Choose either unique_for or debounce_for for a job".into(),
                ))
            }
            (Some(duration), None) => Some(EnqueuePolicy::Unique {
                key: job.unique_id().unwrap_or_default(),
                seconds: duration.as_secs(),
                until_processing: job.unique_until_processing(),
            }),
            (None, Some(duration)) => Some(EnqueuePolicy::Debounce {
                key: job.debounce_id().unwrap_or_default(),
                seconds: duration.as_secs(),
            }),
            (None, None) => None,
        };
        if let Some(policy) = &enqueue_policy {
            policy.validate()?;
        }

        let metadata = Self {
            id: uuid::Uuid::new_v4().to_string(),
            dispatch_id: None,
            job_type: job.job_type().to_string(),
            handler_key: std::any::type_name::<J>().to_string(),
            trace_id: rf_core::current_trace_id(),
            context: rf_core::Context::snapshot(),
            data,
            queue: job.queue().to_string(),
            attempts: 0,
            max_retries: backend_budget,
            max_attempts,
            max_exceptions: job.max_exceptions().filter(|limit| *limit > 0),
            count_crashes_as_exceptions: job.count_crashes_as_exceptions(),
            backoff_secs: job.backoff(),
            enqueue_policy,
            message_group: job.message_group().map(str::to_owned),
            deduplication_id: job.deduplication_id(),
            priority: job.priority(),
            timeout_secs: job.timeout().as_secs(),
            fail_on_timeout: job.fail_on_timeout(),
            delete_when_missing_models: job.delete_when_missing_models(),
            retry_until,
            release_after: None,
            created_at,
            execute_at,
            last_error: None,
        };
        metadata.validate_backoff()?;
        Ok(metadata)
    }

    /// Create delayed job metadata
    pub fn new_delayed<J: Job>(job: &J, delay: Duration) -> Result<Self, QueueError> {
        let mut metadata = Self::new(job)?;
        metadata.execute_at = Some(checked_deadline(metadata.created_at, delay)?);
        Ok(metadata)
    }

    pub(crate) fn prepare_enqueue_policy(&mut self) -> QueueResult<()> {
        if let Some(policy) = &self.enqueue_policy {
            policy.validate()?;
        }
        if self.execute_at.is_none() {
            if let Some(EnqueuePolicy::Debounce { seconds, .. }) = &self.enqueue_policy {
                self.execute_at = Some(checked_deadline(
                    time::OffsetDateTime::now_utc(),
                    Duration::from_secs(*seconds),
                )?);
            }
        }
        Ok(())
    }

    pub(crate) fn require_unrestricted_enqueue(&self) -> QueueResult<()> {
        if self.enqueue_policy.is_some() {
            Err(QueueError::ConfigError(
                "This queue driver does not support atomic uniqueness or debounce policies".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Override the group at the dispatch site.
    pub fn on_group(mut self, group: impl Into<String>) -> Self {
        self.message_group = Some(group.into());
        self
    }

    /// Override the deduplication key at the dispatch site.
    pub fn with_deduplicator(mut self, deduplicate: impl FnOnce() -> String) -> Self {
        self.deduplication_id = Some(deduplicate());
        self
    }

    /// Get the configured delay after a one-based processing attempt.
    ///
    /// This returns `None` when the job uses the queue driver's default.
    pub fn retry_backoff(&self, attempt: u32) -> Option<Duration> {
        if self.release_after.is_some() {
            return self.release_after;
        }
        let index = attempt.saturating_sub(1) as usize;
        self.backoff_secs
            .get(index)
            .or_else(|| self.backoff_secs.last())
            .copied()
            .map(Duration::from_secs)
    }

    pub(crate) fn validate_backoff(&self) -> Result<(), QueueError> {
        self.max_retry_deadline().map(drop)
    }

    pub(crate) fn max_retry_deadline(&self) -> Result<Option<time::OffsetDateTime>, QueueError> {
        self.backoff_secs
            .iter()
            .copied()
            .max()
            .map(|seconds| retry_deadline(Duration::from_secs(seconds)))
            .transpose()
    }

    pub(crate) fn configured_retry_at(
        &self,
        attempt: u32,
    ) -> Result<Option<time::OffsetDateTime>, QueueError> {
        self.retry_backoff(attempt).map(retry_deadline).transpose()
    }

    pub(crate) fn apply_backoff(&mut self, attempt: u32) -> Result<(), QueueError> {
        self.validate_backoff()?;
        if let Some(execute_at) = self.configured_retry_at(attempt)? {
            self.execute_at = Some(execute_at);
        }
        self.release_after = None;
        Ok(())
    }

    /// Check if job should be executed now
    pub fn should_execute(&self) -> bool {
        if let Some(execute_at) = self.execute_at {
            time::OffsetDateTime::now_utc() >= execute_at
        } else {
            true
        }
    }

    /// Check if job can be retried
    pub fn can_retry(&self) -> bool {
        self.attempts < self.max_retries
    }

    /// Mark attempt
    pub fn mark_attempt(&mut self) {
        self.attempts = self.attempts.saturating_add(1);
    }

    /// Mark error
    pub fn mark_error(&mut self, error: String) {
        self.last_error = Some(error);
    }

    /// Deserialize job data
    pub fn deserialize<J: Job>(&self) -> Result<J, QueueError> {
        serde_json::from_slice(&self.data)
            .map_err(|e| QueueError::DeserializationError(e.to_string()))
    }

    /// Convert to JSON bytes
    pub fn to_bytes(&self) -> Result<Vec<u8>, QueueError> {
        serde_json::to_vec(self).map_err(|e| QueueError::SerializationError(e.to_string()))
    }

    /// Create from JSON bytes
    pub fn from_bytes(data: &[u8]) -> Result<Self, QueueError> {
        serde_json::from_slice(data).map_err(|e| QueueError::DeserializationError(e.to_string()))
    }
}

#[doc(hidden)]
pub fn serialize_job_payload<T: Serialize + ?Sized>(job: &T) -> QueueResult<Vec<u8>> {
    serde_json::to_vec(job).map_err(|error| QueueError::SerializationError(error.to_string()))
}

fn checked_deadline(
    start: time::OffsetDateTime,
    interval: Duration,
) -> QueueResult<time::OffsetDateTime> {
    let interval = time::Duration::try_from(interval)
        .map_err(|_| QueueError::ConfigError("Job duration is out of range".into()))?;
    start
        .checked_add(interval)
        .ok_or_else(|| QueueError::ConfigError("Job deadline is out of range".into()))
}

fn retry_deadline(delay: Duration) -> Result<time::OffsetDateTime, QueueError> {
    let invalid =
        || QueueError::ConfigError("Job retry backoff is outside the supported date range".into());
    let now = time::OffsetDateTime::now_utc();
    if delay.is_zero() {
        return Ok(now);
    }
    let delay = time::Duration::try_from(delay).map_err(|_| invalid())?;
    let deadline = now.checked_add(delay).ok_or_else(invalid)?;
    // PostgreSQL stores microseconds. Round up to avoid losing the fractional
    // part when the configured deadline is written to the database.
    let nanos = deadline.nanosecond() % 1_000;
    if nanos == 0 {
        return Ok(deadline);
    }
    deadline
        .checked_add(time::Duration::nanoseconds(i64::from(1_000 - nanos)))
        .ok_or_else(invalid)
}

// Persist interoperable RFC3339 instants and keep the historical UTC wire form.
mod utc_rfc3339 {
    use serde::{Deserialize, Deserializer, Serializer};
    use time::{OffsetDateTime, UtcOffset};

    #[derive(Deserialize)]
    struct Wire(#[serde(with = "time::serde::rfc3339")] OffsetDateTime);

    pub fn serialize<S: Serializer>(
        value: &OffsetDateTime,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        time::serde::rfc3339::serialize(&value.to_offset(UtcOffset::UTC), serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OffsetDateTime, D::Error> {
        Wire::deserialize(deserializer).map(|value| value.0.to_offset(UtcOffset::UTC))
    }

    pub mod option {
        use super::*;

        pub fn serialize<S: Serializer>(
            value: &Option<OffsetDateTime>,
            serializer: S,
        ) -> Result<S::Ok, S::Error> {
            let utc = value.map(|value| value.to_offset(UtcOffset::UTC));
            time::serde::rfc3339::option::serialize(&utc, serializer)
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(
            deserializer: D,
        ) -> Result<Option<OffsetDateTime>, D::Error> {
            Option::<Wire>::deserialize(deserializer)
                .map(|value| value.map(|value| value.0.to_offset(UtcOffset::UTC)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Serialize, Deserialize)]
    struct TestJob {
        message: String,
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

    #[test]
    fn test_job_metadata_creation() {
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();

        assert_eq!(metadata.job_type, "test_job");
        assert_eq!(metadata.queue, "default");
        assert_eq!(metadata.attempts, 0);
        assert_eq!(metadata.max_retries, 3);
    }

    #[test]
    fn test_job_serialization() {
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        let bytes = metadata.to_bytes().unwrap();
        let decoded = JobMetadata::from_bytes(&bytes).unwrap();

        assert_eq!(metadata.id, decoded.id);
        assert_eq!(metadata.job_type, decoded.job_type);
    }

    #[test]
    fn persisted_metadata_preserves_legacy_timestamps_and_missing_delay() {
        let job = TestJob {
            message: "old job".to_string(),
        };
        let mut row = serde_json::to_value(JobMetadata::new(&job).unwrap()).unwrap();
        row["created_at"] = "2026-03-29T01:59:59.123456789+01:00".into();
        row["execute_at"] = "2026-03-29T01:00:00Z".into();
        let restored = JobMetadata::from_bytes(&serde_json::to_vec(&row).unwrap()).unwrap();
        assert_eq!(restored.created_at.nanosecond(), 123_456_789);
        assert_eq!(
            (restored.execute_at.unwrap() - restored.created_at).whole_nanoseconds(),
            876_543_211
        );
        let encoded: serde_json::Value =
            serde_json::from_slice(&restored.to_bytes().unwrap()).unwrap();
        assert!(encoded["created_at"].is_string());
        assert!(encoded["execute_at"].is_string());
        row.as_object_mut().unwrap().remove("execute_at");
        assert!(serde_json::from_value::<JobMetadata>(row)
            .unwrap()
            .execute_at
            .is_none());
        assert!(JobMetadata::new_delayed(&job, Duration::MAX).is_err());
    }

    #[test]
    fn test_job_deserialization() {
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new(&job).unwrap();
        let deserialized: TestJob = metadata.deserialize().unwrap();

        assert_eq!(job.message, deserialized.message);
    }

    #[test]
    fn test_delayed_job() {
        let job = TestJob {
            message: "test".to_string(),
        };

        let metadata = JobMetadata::new_delayed(&job, Duration::from_secs(60)).unwrap();

        assert!(metadata.execute_at.is_some());
        assert!(!metadata.should_execute());
    }

    #[test]
    fn test_retry_logic() {
        let job = TestJob {
            message: "test".to_string(),
        };

        let mut metadata = JobMetadata::new(&job).unwrap();

        assert!(metadata.can_retry());
        metadata.mark_attempt();
        assert_eq!(metadata.attempts, 1);
        assert!(metadata.can_retry());

        metadata.mark_attempt();
        metadata.mark_attempt();
        assert_eq!(metadata.attempts, 3);
        assert!(!metadata.can_retry());
    }
}
