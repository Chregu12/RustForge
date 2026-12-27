//! Atomic enqueue policies for backend drivers that support job ownership.

use crate::{JobMetadata, QueueError, QueueResult};
use serde::{Deserialize, Serialize};

/// A producer-side policy scoped to the concrete job type and queue.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum EnqueuePolicy {
    /// Retain the first accepted job while its ownership lease is active.
    Unique {
        key: String,
        seconds: u64,
        until_processing: bool,
    },
    /// Wait for a quiet period and retain only the latest dispatch.
    Debounce { key: String, seconds: u64 },
}

impl EnqueuePolicy {
    pub(crate) fn validate(&self) -> QueueResult<()> {
        let (key, seconds) = match self {
            Self::Unique { key, seconds, .. } | Self::Debounce { key, seconds } => (key, *seconds),
        };
        if !(1..=31_536_000).contains(&seconds)
            || key.len() > 512
            || key.chars().any(char::is_control)
        {
            return Err(QueueError::ConfigError(
                "An enqueue policy requires a printable key and a duration between one second and one year".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn field(&self, job: &JobMetadata) -> String {
        let (prefix, key) = match self {
            Self::Unique { key, .. } => ("u", key),
            Self::Debounce { key, .. } => ("d", key),
        };
        let kind = if job.handler_key.is_empty() {
            job.job_type.as_str()
        } else {
            job.handler_key.as_str()
        };
        format!("{prefix}:{}:{kind}:{key}", kind.len())
    }
}
