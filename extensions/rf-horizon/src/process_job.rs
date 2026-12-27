//! Run a known job type in a managed executable instead of a Tokio handler.

use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    time::Duration,
};

use rf_core::{process::ProcessError, Process};
use rf_queue::{Job, QueueError, Worker};

/// Application-owned configuration for a process-isolated job type.
///
/// The executable and arguments come from application configuration.
/// The queue payload reaches the executable over standard input as JSON.
#[derive(Debug, Clone)]
pub struct ProcessJob {
    executable: PathBuf,
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    timeout: Duration,
    max_input_bytes: usize,
}

impl ProcessJob {
    pub fn new(
        executable: impl Into<PathBuf>,
        timeout: Duration,
        max_input_bytes: usize,
    ) -> anyhow::Result<Self> {
        let executable = executable.into();
        anyhow::ensure!(
            executable.is_absolute(),
            "job executable must be an absolute path"
        );
        anyhow::ensure!(
            !timeout.is_zero() && max_input_bytes > 0,
            "job process limits must be positive"
        );
        Ok(Self {
            executable,
            arguments: Vec::new(),
            environment: Vec::new(),
            timeout,
            max_input_bytes,
        })
    }

    pub fn arg(mut self, value: impl AsRef<OsStr>) -> Self {
        self.arguments.push(value.as_ref().to_owned());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.environment
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Register with the normal receipt-based queue worker. The existing
    /// supervisor timeout and retry limits still apply to the whole attempt.
    pub fn register<J: Job + 'static>(self, worker: Worker) -> Worker {
        let isolated = std::sync::Arc::new(self);
        worker.handle::<J>(move |job| {
            let isolated = isolated.clone();
            Box::pin(async move { isolated.run(&job).await })
        })
    }

    pub async fn run<J: Job>(&self, job: &J) -> Result<(), QueueError> {
        let mut writer = BoundedInput::new(self.max_input_bytes);
        serde_json::to_writer(&mut writer, job).map_err(|_| {
            QueueError::PermanentFailure(
                "process job exceeds its input limit or cannot be serialized".into(),
            )
        })?;
        let mut process = Process::new(&self.executable)
            .args(&self.arguments)
            .env_clear()
            .input(writer.bytes)
            .timeout(self.timeout)
            .output_limit(0)
            .managed_tree();
        for (key, value) in &self.environment {
            process = process.env(key, value);
        }
        match process.run().await {
            Ok(outcome) if outcome.status.success() => Ok(()),
            Ok(_) => Err(QueueError::JobFailed(
                "isolated process returned a nonzero status".into(),
            )),
            Err(ProcessError::TimedOut(limit)) => Err(QueueError::Timeout(limit.as_secs().max(1))),
            Err(_) => Err(QueueError::JobFailed(
                "isolated process could not complete".into(),
            )),
        }
    }
}

struct BoundedInput {
    bytes: Vec<u8>,
    limit: usize,
}

impl BoundedInput {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }
}

impl std::io::Write for BoundedInput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit - self.bytes.len() {
            return Err(std::io::Error::other("process input exceeds byte limit"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
