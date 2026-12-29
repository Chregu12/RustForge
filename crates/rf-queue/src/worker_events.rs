//! Metadata and outcomes exposed by the worker's in-process listener.

use crate::{JobReservation, QueueErrorKind, WorkOutcome};
use std::time::Duration;
use uuid::Uuid;

/// The metadata of one reservation handled by a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JobAttempt {
    /// Identifies this worker execution, including re-delivery of the same attempt.
    pub execution_id: Uuid,
    /// The job's stable ID across retries.
    pub job_id: String,
    /// The application's job type label.
    pub job_type: String,
    /// The logical queue on the reserved job.
    pub queue: String,
    /// The request correlation ID, when set at dispatch.
    pub trace_id: Option<Uuid>,
    /// The reservation's one-based attempt number.
    pub attempt: u32,
}

impl JobAttempt {
    pub(crate) fn new(reservation: &JobReservation) -> Self {
        let metadata = reservation.metadata();
        Self {
            execution_id: Uuid::new_v4(),
            job_id: metadata.id.clone(),
            job_type: metadata.job_type.clone(),
            queue: metadata.queue.clone(),
            trace_id: metadata.trace_id,
            attempt: reservation.attempt_number(),
        }
    }
}

/// A redacted reason why an attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum JobException {
    /// A categorized error from the registered handler or its worker timeout.
    Error(QueueErrorKind),
    /// The registered handler panicked.
    Panic,
    /// No handler was registered for the reserved type.
    MissingHandler,
    /// The worker rejected a reservation above its configured attempt limit.
    AttemptLimitExceeded,
    /// The exception budget was exhausted before the next execution.
    ExceptionLimitExceeded,
    /// The job reached its retry deadline.
    RetryDeadlineExceeded,
}

/// A worker event and the reservation it describes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkerEvent {
    /// Correlation and routing metadata for this reservation.
    pub job: JobAttempt,
    /// The observed step and its result, where applicable.
    pub kind: WorkerEventKind,
}

/// A step in one reservation's worker lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum WorkerEventKind {
    /// The worker is about to invoke the registered handler, including decoding.
    JobProcessing,
    /// The handler completed and the backend acknowledged completion.
    JobProcessed { duration: Duration },
    /// The backend acknowledged a terminal failure.
    JobFailed { exception: JobException },
    /// The handler failed, or a worker precondition rejected the reservation.
    JobExceptionOccurred { exception: JobException },
    /// The final event after the backend returned from recording the outcome.
    JobAttempted {
        /// Time spent invoking the registered handler, including decoding.
        /// Absent when a precondition prevented calling the handler.
        duration: Option<Duration>,
        /// Execution or precondition failure, if any.
        exception: Option<JobException>,
        /// The disposition requested by the worker.
        disposition: WorkOutcome,
        /// Whether the backend acknowledged that disposition.
        acknowledgement: Result<(), QueueErrorKind>,
    },
}
