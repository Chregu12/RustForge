//! Typed JSON messages between the application and a trusted executable.
use super::{fake, Process, ProcessError, ProcessOutput};
use crate::{concurrency::TaskError, Concurrency};
use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, Read, Write};

/// Failures of a subprocess task. A nonzero exit is never decoded as success.
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error(transparent)]
    Task(#[from] TaskError),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error("the worker exited unsuccessfully with status {0}")]
    Exit(std::process::ExitStatus),
    #[error("the worker returned more than the configured output limit")]
    Truncated,
    #[error("the worker input exceeded its byte limit")]
    InputLimit,
    #[error("worker input/output failed")]
    Io(#[from] io::Error),
    #[error("invalid worker JSON")]
    Json(#[from] serde_json::Error),
}

/// Entry point for a Rust worker that handles one typed request on stdin.
/// Keep logs on stderr. Only the compiled application chooses the function.
pub struct JsonWorker;

impl JsonWorker {
    /// Read a single bounded JSON request and write one JSON result.
    pub fn serve<I: DeserializeOwned, O: Serialize>(
        max_bytes: usize,
        handle: impl FnOnce(I) -> O,
    ) -> Result<(), WorkerError> {
        Self::handle(io::stdin().lock(), io::stdout().lock(), max_bytes, handle)
    }

    fn handle<I: DeserializeOwned, O: Serialize>(
        input: impl Read,
        mut output: impl Write,
        max_bytes: usize,
        handle: impl FnOnce(I) -> O,
    ) -> Result<(), WorkerError> {
        let mut bytes = Vec::new();
        input
            .take((max_bytes as u64).saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(WorkerError::InputLimit);
        }
        let value = handle(serde_json::from_slice(&bytes)?);
        serde_json::to_writer(&mut output, &value)?;
        output.flush()?;
        Ok(())
    }
}

impl ProcessOutput {
    /// Validate the status and decode the complete captured result.
    pub fn json<T: DeserializeOwned>(&self) -> Result<T, WorkerError> {
        if !self.status.success() {
            return Err(WorkerError::Exit(self.status));
        }
        if self.stdout.truncated {
            return Err(WorkerError::Truncated);
        }
        Ok(serde_json::from_slice(&self.stdout.bytes)?)
    }
}

impl Concurrency {
    /// Run one executable per item with bounded concurrency, each in its own
    /// managed process group. The returned vector preserves the input order.
    /// Task-local process fakes are consumed in that same order.
    pub async fn processes(
        self,
        jobs: impl IntoIterator<Item = Process>,
    ) -> Vec<Result<ProcessOutput, WorkerError>> {
        let jobs = jobs.into_iter().map(Process::managed_tree);
        if fake::is_active() {
            let mut results = Vec::new();
            for job in jobs {
                results.push(job.run().await.map_err(WorkerError::from));
            }
            return results;
        }
        self.run(jobs.map(Process::run))
            .await
            .into_iter()
            .map(|item| item?.map_err(WorkerError::from))
            .collect()
    }

    /// Run trusted JSON workers. Each result independently reports protocol,
    /// timeout, spawn and nonzero-exit failures without discarding other slots.
    pub async fn json_processes<T: DeserializeOwned>(
        self,
        jobs: impl IntoIterator<Item = Process>,
    ) -> Vec<Result<T, WorkerError>> {
        self.processes(jobs)
            .await
            .into_iter()
            .map(|result| result?.json())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_exact_limit_and_never_invokes_handlers_for_bad_requests() {
        let mut bytes = Vec::new();
        JsonWorker::handle(&b"12"[..], &mut bytes, 2, |n: u64| n * 3).unwrap();
        assert_eq!(bytes, b"36");
        let unexpected = |_: u32| -> u32 { panic!("unexpected invocation") };
        assert!(matches!(
            JsonWorker::handle(&b"123"[..], &mut bytes, 2, unexpected),
            Err(WorkerError::InputLimit)
        ));
        assert!(matches!(
            JsonWorker::handle(&b"12x"[..], &mut bytes, 3, unexpected),
            Err(WorkerError::Json(_))
        ));
        assert_eq!(bytes, b"36");
    }
}
