//! Payload-free instrumentation for operations at application integration boundaries.

use std::{future::Future, time::Instant};

use serde_json::json;

use crate::{Entry, EntryType, Telescope};

/// Application-selected operation. Labels must be static code identifiers or route
/// templates. For outbound HTTP supply a service alias and never the URL.
#[derive(Debug, Clone, Copy)]
pub enum ObservedOperation {
    HttpClient { service: &'static str },
    Gate { ability: &'static str },
    Command { name: &'static str },
    Schedule { name: &'static str },
    Redis { command: &'static str },
}

impl ObservedOperation {
    fn fields(self) -> (EntryType, &'static str) {
        match self {
            Self::HttpClient { service } => (EntryType::HttpClient, service),
            Self::Gate { ability } => (EntryType::Gate, ability),
            Self::Command { name } => (EntryType::Command, name),
            Self::Schedule { name } => (EntryType::Schedule, name),
            Self::Redis { command } => (EntryType::Redis, command),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservedOutcome {
    Succeeded,
    Failed,
    Denied,
    HttpStatus(u16),
}

impl ObservedOutcome {
    fn fields(self) -> (&'static str, Option<u16>) {
        match self {
            Self::Succeeded => ("succeeded", None),
            Self::Failed => ("failed", None),
            Self::Denied => ("denied", None),
            Self::HttpStatus(status) => (
                if status >= 400 { "failed" } else { "succeeded" },
                Some(status),
            ),
        }
    }
}

impl Telescope {
    /// Measure completed operations explicitly instrumented by the application.
    /// Input, output, error payloads and dynamic request identifiers are omitted.
    /// A telemetry write failure is tracked by storage and leaves the result intact.
    pub async fn observe<T>(
        &self,
        operation: ObservedOperation,
        run: impl Future<Output = T>,
        classify: impl FnOnce(&T) -> ObservedOutcome,
    ) -> T {
        let started = Instant::now();
        let result = run.await;
        if !self.is_enabled() {
            return result;
        }
        let (kind, label) = operation.fields();
        if label.is_empty()
            || label.len() > 128
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
        {
            return result;
        }
        let (outcome, http_status) = classify(&result).fields();
        self.storage()
            .store(
                Entry::new(
                    kind,
                    json!({
                        "label": label,
                        "status": outcome,
                        "http_status": http_status,
                        "duration_ms": started.elapsed().as_secs_f64() * 1000.0,
                    }),
                )
                .with_tag(label),
            )
            .await;
        result
    }
}
