//! Job batching with progress tracking

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use tokio::sync::watch;
use uuid::Uuid;

/// Job trait for batch execution
#[async_trait]
pub trait Job: Send + Sync {
    async fn handle(&self) -> Result<()>;
    fn name(&self) -> String;
}

/// Batch status
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum BatchStatus {
    Pending,
    Processing,
    Completed,
    Failed,
    Cancelled,
}

/// Batch progress information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchProgress {
    pub batch_id: String,
    pub name: String,
    pub total_jobs: usize,
    pub pending_jobs: usize,
    pub failed_jobs: usize,
    pub status: BatchStatus,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl BatchProgress {
    /// Calculate progress percentage (0.0 to 1.0)
    pub fn progress(&self) -> f64 {
        if self.total_jobs == 0 {
            return 1.0;
        }
        let completed = self.total_jobs.saturating_sub(self.pending_jobs);
        completed as f64 / self.total_jobs as f64
    }

    /// Check if batch is finished
    pub fn is_finished(&self) -> bool {
        matches!(
            self.status,
            BatchStatus::Completed | BatchStatus::Failed | BatchStatus::Cancelled
        )
    }
}

type ThenCallback = Arc<dyn Fn(&BatchProgress) + Send + Sync>;
type CatchCallback = Arc<dyn Fn(&BatchProgress, &str) + Send + Sync>;

/// Job batch for managing multiple related jobs
pub struct Batch {
    id: String,
    name: String,
    jobs: Vec<Arc<dyn Job>>,
    created_at: DateTime<Utc>,
    then_callback: Option<ThenCallback>,
    catch_callback: Option<CatchCallback>,
}

impl Batch {
    /// Create a new batch with a name
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: name.into(),
            jobs: Vec::new(),
            created_at: Utc::now(),
            then_callback: None,
            catch_callback: None,
        }
    }

    /// Replace all jobs. Building a batch does not require a Tokio runtime.
    pub fn jobs(mut self, jobs: Vec<Arc<dyn Job>>) -> Self {
        self.jobs = jobs;
        self
    }

    /// Append a single job.
    pub fn add_job(mut self, job: Arc<dyn Job>) -> Self {
        self.jobs.push(job);
        self
    }

    /// Set callback to execute when all jobs complete successfully
    pub fn then<F>(mut self, callback: F) -> Self
    where
        F: Fn(&BatchProgress) + Send + Sync + 'static,
    {
        self.then_callback = Some(Arc::new(callback));
        self
    }

    /// Set callback to execute when a job fails
    pub fn catch<F>(mut self, callback: F) -> Self
    where
        F: Fn(&BatchProgress, &str) + Send + Sync + 'static,
    {
        self.catch_callback = Some(Arc::new(callback));
        self
    }

    /// Dispatch the batch. The final job list is the only source of the
    /// counters. No asynchronous builder update can overwrite completed work.
    pub async fn dispatch(self) -> Result<BatchHandle> {
        let progress = BatchProgress {
            batch_id: self.id.clone(),
            name: self.name,
            total_jobs: self.jobs.len(),
            pending_jobs: self.jobs.len(),
            failed_jobs: 0,
            status: BatchStatus::Processing,
            created_at: self.created_at,
            finished_at: None,
        };
        let (updates, receiver) = watch::channel(progress);
        let publisher = Publisher(updates);
        tokio::spawn(async move {
            for job in self.jobs {
                let result = AssertUnwindSafe(async {
                    let name = job.name();
                    job.handle()
                        .await
                        .map_err(|error| format!("{name}: {error}"))
                })
                .catch_unwind()
                .await
                .unwrap_or_else(|_| Err("Job panicked".to_owned()));
                publisher.0.send_modify(|progress| {
                    progress.pending_jobs -= 1;
                    if result.is_err() {
                        progress.failed_jobs += 1;
                    }
                });
                if let (Err(message), Some(callback)) = (result, &self.catch_callback) {
                    // User code must never run while a progress lock is held.
                    let snapshot = publisher.0.borrow().clone();
                    if catch_unwind(AssertUnwindSafe(|| callback(&snapshot, &message))).is_err() {
                        // A reporting failure must not strand the rest of the batch.
                        eprintln!(
                            "Horizon failure callback panicked for batch {}",
                            snapshot.batch_id
                        );
                    }
                }
            }
            let mut final_state = publisher.0.borrow().clone();
            final_state.finished_at = Some(Utc::now());
            final_state.status = if final_state.failed_jobs > 0 {
                BatchStatus::Failed
            } else {
                BatchStatus::Completed
            };
            if let (BatchStatus::Completed, Some(callback)) =
                (&final_state.status, self.then_callback)
            {
                if catch_unwind(AssertUnwindSafe(|| callback(&final_state))).is_err() {
                    final_state.status = BatchStatus::Failed;
                }
            }
            publisher.0.send_replace(final_state);
        });

        Ok(BatchHandle {
            id: self.id,
            progress: receiver,
        })
    }

    /// Get batch ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Get batch name
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// Mark an interrupted dispatch terminal even if its runtime is shut down
/// before the worker's first poll.
struct Publisher(watch::Sender<BatchProgress>);

impl Drop for Publisher {
    fn drop(&mut self) {
        self.0.send_if_modified(|progress| {
            if progress.is_finished() {
                return false;
            }
            progress.status = BatchStatus::Cancelled;
            progress.finished_at = Some(Utc::now());
            true
        });
    }
}

/// Handle to a dispatched batch for querying status
#[derive(Clone)]
pub struct BatchHandle {
    id: String,
    progress: watch::Receiver<BatchProgress>,
}

impl BatchHandle {
    /// Get the batch ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Get current progress (0.0 to 1.0)
    pub async fn progress(&self) -> f64 {
        self.progress.borrow().progress()
    }

    /// Get full progress information
    pub async fn status(&self) -> BatchProgress {
        self.progress.borrow().clone()
    }

    /// Check if batch is finished
    pub async fn is_finished(&self) -> bool {
        self.progress.borrow().is_finished()
    }

    /// Wait for batch to complete
    pub async fn wait(&self) -> BatchProgress {
        let mut receiver = self.progress.clone();
        loop {
            let snapshot = receiver.borrow_and_update().clone();
            if snapshot.is_finished() {
                return snapshot;
            }
            if receiver.changed().await.is_err() {
                return receiver.borrow().clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestJob {
        name: String,
        should_fail: bool,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self) -> Result<()> {
            if self.should_fail {
                anyhow::bail!("Job failed intentionally");
            }
            Ok(())
        }

        fn name(&self) -> String {
            self.name.clone()
        }
    }

    #[tokio::test]
    async fn test_batch_creation() {
        let batch = Batch::new("test-batch");
        assert_eq!(batch.name(), "test-batch");
        assert!(!batch.id().is_empty());
    }

    #[tokio::test]
    async fn test_batch_with_successful_jobs() {
        let jobs: Vec<Arc<dyn Job>> = vec![
            Arc::new(TestJob {
                name: "job1".to_string(),
                should_fail: false,
            }),
            Arc::new(TestJob {
                name: "job2".to_string(),
                should_fail: false,
            }),
        ];

        let handle = Batch::new("success-batch")
            .jobs(jobs)
            .dispatch()
            .await
            .unwrap();

        let result = handle.wait().await;
        assert_eq!(result.status, BatchStatus::Completed);
        assert_eq!(result.failed_jobs, 0);
        assert_eq!(result.progress(), 1.0);
    }

    #[tokio::test]
    async fn test_batch_with_failed_jobs() {
        let jobs: Vec<Arc<dyn Job>> = vec![
            Arc::new(TestJob {
                name: "job1".to_string(),
                should_fail: false,
            }),
            Arc::new(TestJob {
                name: "job2".to_string(),
                should_fail: true,
            }),
        ];

        let handle = Batch::new("failed-batch")
            .jobs(jobs)
            .dispatch()
            .await
            .unwrap();

        let result = handle.wait().await;
        assert_eq!(result.status, BatchStatus::Failed);
        assert_eq!(result.failed_jobs, 1);
    }

    #[derive(Default)]
    struct PausedJob {
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait]
    impl Job for PausedJob {
        async fn handle(&self) -> Result<()> {
            self.entered.notify_one();
            self.resume.notified().await;
            Ok(())
        }

        fn name(&self) -> String {
            "paused".into()
        }
    }

    fn fast_job() -> Arc<dyn Job> {
        Arc::new(TestJob {
            name: "fast".into(),
            should_fail: false,
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_batch_progress_tracking() {
        let paused = Arc::new(PausedJob::default());
        let handle = Batch::new("progress-batch")
            .add_job(fast_job())
            .jobs(vec![fast_job(), paused.clone()])
            .add_job(fast_job())
            .dispatch()
            .await
            .unwrap();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            paused.entered.notified(),
        )
        .await
        .unwrap();
        let mid = handle.status().await;
        assert_eq!((mid.total_jobs, mid.pending_jobs), (3, 2));
        assert_eq!(handle.progress().await, 1.0 / 3.0);
        assert_eq!(mid.status, BatchStatus::Processing);
        paused.resume.notify_one();
        let other = handle.clone();
        let (result, second) = tokio::join!(handle.wait(), other.wait());
        assert_eq!(result.status, BatchStatus::Completed);
        assert_eq!(result.pending_jobs, 0);
        assert_eq!(result.progress(), 1.0);
        assert_eq!(result.finished_at, second.finished_at);
    }

    #[test]
    fn building_outside_runtime_and_cancelling_a_worker_are_safe() {
        let batch = Batch::new("cancelled").add_job(Arc::new(PausedJob::default()));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let handle = runtime.block_on(batch.dispatch()).unwrap();
        drop(runtime);
        let result = futures::executor::block_on(handle.wait());
        assert_eq!(result.status, BatchStatus::Cancelled);
        assert!(result.finished_at.is_some());
    }

    #[tokio::test]
    async fn job_and_callback_panics_do_not_leave_waiters_stuck() {
        struct Panic;
        #[async_trait]
        impl Job for Panic {
            async fn handle(&self) -> Result<()> {
                panic!("intentional job failure")
            }
            fn name(&self) -> String {
                "panic".into()
            }
        }
        let failed = Batch::new("failure")
            .jobs(vec![Arc::new(Panic), fast_job()])
            .catch(|_, _| panic!("intentional callback failure"))
            .dispatch()
            .await
            .unwrap()
            .wait()
            .await;
        assert_eq!(failed.status, BatchStatus::Failed);
        assert_eq!((failed.pending_jobs, failed.failed_jobs), (0, 1));
        let callback = Batch::new("empty")
            .then(|_| panic!("intentional callback failure"))
            .dispatch()
            .await
            .unwrap()
            .wait()
            .await;
        assert_eq!(callback.status, BatchStatus::Failed);
        assert_eq!(callback.progress(), 1.0);
    }

    #[tokio::test]
    async fn test_batch_then_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let jobs: Vec<Arc<dyn Job>> = vec![Arc::new(TestJob {
            name: "job1".to_string(),
            should_fail: false,
        })];

        let handle = Batch::new("then-batch")
            .jobs(jobs)
            .then(move |_| {
                called_clone.store(true, Ordering::SeqCst);
            })
            .dispatch()
            .await
            .unwrap();

        handle.wait().await;
        assert!(called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn test_batch_catch_callback() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let called = Arc::new(AtomicBool::new(false));
        let called_clone = Arc::clone(&called);

        let jobs: Vec<Arc<dyn Job>> = vec![Arc::new(TestJob {
            name: "job1".to_string(),
            should_fail: true,
        })];

        let handle = Batch::new("catch-batch")
            .jobs(jobs)
            .catch(move |_, _| {
                called_clone.store(true, Ordering::SeqCst);
            })
            .dispatch()
            .await
            .unwrap();

        handle.wait().await;
        assert!(called.load(Ordering::SeqCst));
    }
}
