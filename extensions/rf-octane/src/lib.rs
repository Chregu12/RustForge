//! Long-lived HTTP workers with independent application factories.
//!
//! Management runs through a project-local file lock and control directory.
//! The server never adds management routes to an application's public API.
mod control;
use anyhow::ensure;
pub use anyhow::Result;
pub use control::{Action, Control};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use uuid::Uuid;
#[cfg(feature = "server")]
mod engine;
#[cfg(feature = "server")]
mod services;
#[cfg(feature = "server")]
pub use engine::{Octane, Worker};
#[cfg(feature = "server")]
pub use services::{Shared, Table, Tick};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub workers: usize,
    /// Zero allows a worker to serve requests until explicitly reloaded.
    pub max_requests: u64,
    /// A zero deadline disables request timeouts, e.g. for an SSE service.
    pub max_execution_ms: u64,
    pub max_in_flight: usize,
    /// Bound open sockets separately from in-flight requests (HTTP/2).
    pub max_connections: usize,
    /// Time to receive the first request headers, including protocol detection.
    pub header_timeout_ms: u64,
    pub task_workers: usize,
    pub cache_entries: usize,
    pub drain_ms: u64,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            workers: std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(16),
            max_requests: 500,
            max_execution_ms: 30_000,
            max_in_flight: 1024,
            max_connections: 4096,
            header_timeout_ms: 10_000,
            task_workers: 4,
            cache_entries: 4096,
            drain_ms: 30_000,
        }
    }
}
impl Options {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=1024).contains(&self.workers),
            "workers must be in 1..=1024"
        );
        ensure!(
            (1..=1024).contains(&self.task_workers),
            "task workers must be in 1..=1024"
        );
        ensure!(
            (1..=1_000_000).contains(&self.max_in_flight),
            "max in-flight requests must be in 1..=1000000"
        );
        ensure!(
            (1..=1_000_000).contains(&self.max_connections),
            "invalid connection limit"
        );
        ensure!(
            (1..=300_000).contains(&self.header_timeout_ms),
            "invalid header timeout"
        );
        ensure!(
            (1..=10_000_000).contains(&self.cache_entries),
            "invalid cache capacity"
        );
        ensure!(
            self.max_execution_ms <= 86_400_000,
            "invalid execution deadline"
        );
        ensure!(
            (1..=86_400_000).contains(&self.drain_ms),
            "invalid shutdown deadline"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerStatus {
    pub slot: usize,
    pub serial: u64,
    pub requests: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Status {
    pub instance: Uuid,
    pub pid: u32,
    pub listen: SocketAddr,
    /// The selected listener terminates TLS in the worker pool.
    #[serde(default)]
    pub https: bool,
    pub generation: u64,
    pub workers: Vec<WorkerStatus>,
    #[serde(default)]
    pub connections: usize,
    pub in_flight: usize,
    pub requests: u64,
    pub rejected: u64,
    pub timeouts: u64,
    pub failures: u64,
    pub recycled: u64,
    pub stopping: bool,
}
