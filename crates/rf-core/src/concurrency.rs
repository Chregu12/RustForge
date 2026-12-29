//! Bounded groups of independent asynchronous tasks on the active Tokio runtime.
//!
//! ```
//! use rf_core::Concurrency;
//! use std::{future::ready, num::NonZeroUsize};
//!
//! # #[tokio::main]
//! # async fn main() {
//! let results = Concurrency::new(NonZeroUsize::new(2).unwrap())
//!     .run([ready(42), ready(7)])
//!     .await;
//! assert_eq!(*results[0].as_ref().unwrap(), 42);
//! assert_eq!(*results[1].as_ref().unwrap(), 7);
//! # }
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroUsize;
use std::time::Duration;

use tokio::task::{JoinError, JoinSet};

/// A task's runtime failure. Values returned by the task remain in its output type.
#[derive(Debug, thiserror::Error)]
pub enum TaskError {
    /// The running task exceeded its configured duration.
    #[error("task exceeded its time limit of {0:?}")]
    TimedOut(Duration),
    /// The Tokio task panicked or was cancelled.
    #[error(transparent)]
    Join(#[from] JoinError),
}

/// Run a batch of independent futures with bounded concurrency and ordered results.
///
/// Tasks execute on the current Tokio runtime. Each result is placed at its
/// input position, including task failures. Dropping the group future aborts
/// its outstanding Tokio tasks. Cancelled async tasks must yield so they can
/// stop. Work the tasks separately spawn has its own lifecycle.
#[derive(Debug, Clone, Copy)]
pub struct Concurrency {
    limit: NonZeroUsize,
    timeout: Option<Duration>,
}

impl Concurrency {
    /// Execute sequentially without spawning, preserving the caller's task
    /// locals. This driver also accepts futures borrowing stack variables.
    /// Each item retains the configured deadline.
    pub async fn run_inline<I, F, T>(self, tasks: I) -> Vec<Result<T, TaskError>>
    where
        I: IntoIterator<Item = F>,
        F: Future<Output = T>,
    {
        let mut output = Vec::new();
        for task in tasks {
            output.push(if let Some(limit) = self.timeout {
                tokio::time::timeout(limit, task)
                    .await
                    .map_err(|_| TaskError::TimedOut(limit))
            } else {
                Ok(task.await)
            });
        }
        output
    }

    /// Set the maximum number of tasks started but not yet joined.
    pub const fn new(limit: NonZeroUsize) -> Self {
        Self {
            limit,
            timeout: None,
        }
    }

    /// Set a deadline for each task once it starts. Waiting for a slot is excluded.
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Run the supplied futures and return their outputs in input order.
    pub async fn run<I, F, T>(self, tasks: I) -> Vec<Result<T, TaskError>>
    where
        I: IntoIterator<Item = F>,
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let mut pending = tasks.into_iter().fuse();
        let mut active = JoinSet::new();
        let mut indices = HashMap::new();
        let mut outputs = Vec::new();

        loop {
            while active.len() < self.limit.get() {
                let Some(task) = pending.next() else {
                    break;
                };
                let handle = active.spawn(async move {
                    if let Some(limit) = self.timeout {
                        tokio::time::timeout(limit, task)
                            .await
                            .map_err(|_| TaskError::TimedOut(limit))
                    } else {
                        Ok(task.await)
                    }
                });
                indices.insert(handle.id(), outputs.len());
                outputs.push(None);
            }

            let Some(joined) = active.join_next_with_id().await else {
                break;
            };
            let (id, output) = match joined {
                Ok((id, output)) => (id, output),
                Err(error) => (error.id(), Err(TaskError::Join(error))),
            };
            let index = indices.remove(&id).expect("every task has an input index");
            outputs[index] = Some(output);
        }

        outputs
            .into_iter()
            .map(|output| output.expect("every started task was joined"))
            .collect()
    }
}
