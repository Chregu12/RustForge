//! Error types for queue operations

use thiserror::Error;

/// Queue errors
#[derive(Debug, Error)]
pub enum QueueError {
    #[error("Job execution failed: {0}")]
    JobFailed(String),

    /// Release an attempt without counting an unhandled exception.
    #[error("Job released after {0:?}")]
    Released(std::time::Duration),

    #[error("Job permanently failed: {0}")]
    PermanentFailure(String),

    #[error("Job serialization failed: {0}")]
    SerializationError(String),

    #[error("Job deserialization failed: {0}")]
    DeserializationError(String),

    #[error("Queue backend error: {0}")]
    BackendError(String),

    #[error("Backend error: {0}")]
    Backend(String),

    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Job timeout after {0}s")]
    Timeout(u64),

    #[error("A referenced model is missing or inaccessible")]
    MissingModel,

    #[error("Job not found: {0}")]
    JobNotFound(String),

    #[error("Worker error: {0}")]
    WorkerError(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),
}

/// The category of a queue error, without its original message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueueErrorKind {
    Job,
    Serialization,
    Deserialization,
    Backend,
    Connection,
    Timeout,
    MissingJob,
    Worker,
    Configuration,
}

impl QueueError {
    /// Describe the error without exposing its original message.
    pub fn kind(&self) -> QueueErrorKind {
        match self {
            Self::JobFailed(_)
            | Self::PermanentFailure(_)
            | Self::Released(_)
            | Self::MissingModel => QueueErrorKind::Job,
            Self::SerializationError(_) => QueueErrorKind::Serialization,
            Self::DeserializationError(_) => QueueErrorKind::Deserialization,
            Self::BackendError(_) | Self::Backend(_) => QueueErrorKind::Backend,
            Self::ConnectionError(_) => QueueErrorKind::Connection,
            Self::Timeout(_) => QueueErrorKind::Timeout,
            Self::JobNotFound(_) => QueueErrorKind::MissingJob,
            Self::WorkerError(_) => QueueErrorKind::Worker,
            Self::ConfigError(_) => QueueErrorKind::Configuration,
        }
    }

    pub(crate) fn category(&self) -> &'static str {
        match self.kind() {
            QueueErrorKind::Job => "job",
            QueueErrorKind::Serialization => "serialization",
            QueueErrorKind::Deserialization => "deserialization",
            QueueErrorKind::Backend => "backend",
            QueueErrorKind::Connection => "connection",
            QueueErrorKind::Timeout => "timeout",
            QueueErrorKind::MissingJob => "missing_job",
            QueueErrorKind::Worker => "worker",
            QueueErrorKind::Configuration => "configuration",
        }
    }
}

/// Result type for queue operations
pub type QueueResult<T> = Result<T, QueueError>;
