//! Job scheduling with cron-like patterns

use crate::error::SchedulerError;
use crate::job::Job;
use crate::queue::QueueManager;
use jiff::Timestamp;
use jiff_cron::Schedule;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

/// Type alias for an async dispatch function that enqueues a job via QueueManager
type DispatchFn = Arc<
    dyn Fn(
            Arc<QueueManager>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), SchedulerError>> + Send>>
        + Send
        + Sync,
>;

/// Scheduled job entry
#[derive(Clone)]
struct ScheduledJob {
    /// Cron schedule
    schedule: Schedule,

    /// Dispatch function that creates and enqueues the job via QueueManager
    dispatch: DispatchFn,

    /// Job name for logging
    name: String,
}

struct PendingJob {
    job: ScheduledJob,
    next_due: Option<Timestamp>,
}

impl PendingJob {
    fn new(job: ScheduledJob, started_at: Timestamp) -> Self {
        let next_due = job
            .schedule
            .after(started_at.to_zoned(jiff::tz::TimeZone::UTC))
            .next()
            .map(|due| due.timestamp());
        Self { job, next_due }
    }

    async fn dispatch_due(&mut self, now: Timestamp, manager: &Arc<QueueManager>) {
        let Some(due_at) = self.next_due.filter(|due_at| *due_at <= now) else {
            return;
        };

        // Coalesce missed occurrences and consume this slot before attempting
        // dispatch. A queue error may mean the enqueue happened but its reply
        // was lost, so retrying the same slot could enqueue it twice.
        self.next_due = self
            .job
            .schedule
            .after(now.to_zoned(jiff::tz::TimeZone::UTC))
            .next()
            .map(|due| due.timestamp());
        match (self.job.dispatch)(Arc::clone(manager)).await {
            Ok(()) => tracing::info!(name = %self.job.name, %due_at, "Scheduled job enqueued"),
            Err(error) => {
                tracing::error!(name = %self.job.name, %due_at, %error, "Scheduled job enqueue failed")
            }
        }
    }
}

/// Job scheduler for cron-like scheduled tasks
///
/// # Example
///
/// ```ignore
/// use rf_jobs::{Scheduler, QueueManager};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let manager = QueueManager::new("redis://localhost:6379").await?;
/// let mut scheduler = Scheduler::new(manager);
///
/// // Schedule job every day at midnight
/// scheduler.schedule("0 0 * * *", "daily-report", || {
///     DailyReportJob
/// })?;
///
/// // Start scheduler
/// scheduler.start().await?;
/// # Ok(())
/// # }
/// ```
pub struct Scheduler {
    queue_manager: Arc<QueueManager>,
    schedules: Vec<ScheduledJob>,
    handle: Option<JoinHandle<()>>,
    shutdown_tx: broadcast::Sender<()>,
}

impl Scheduler {
    /// Create new scheduler
    pub fn new(queue_manager: QueueManager) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);

        Self {
            queue_manager: Arc::new(queue_manager),
            schedules: Vec::new(),
            handle: None,
            shutdown_tx,
        }
    }

    /// Schedule a job in UTC. Five-field expressions default to second zero.
    ///
    /// # Arguments
    ///
    /// * `cron_expr` - Cron expression (e.g., "0 0 * * *" for daily at midnight).
    ///   Seconds-first expressions and cron aliases are also supported. Weekday
    ///   numbers follow the cron crate (1 = Sunday); names such as `MON` also work.
    /// * `name` - Job name for logging
    /// * `job_factory` - Function that creates the job
    ///
    /// # Example
    ///
    /// ```ignore
    /// scheduler.schedule("*/15 * * * *", "cache-cleanup", || {
    ///     CacheCleanupJob
    /// })?;
    /// ```
    pub fn schedule<F, J>(
        &mut self,
        cron_expr: &str,
        name: &str,
        job_factory: F,
    ) -> Result<(), SchedulerError>
    where
        F: Fn() -> J + Send + Sync + 'static,
        J: Job + 'static,
    {
        let cron_expr = if cron_expr.split_whitespace().count() == 5 {
            format!("0 {cron_expr}")
        } else {
            cron_expr.to_owned()
        };
        let schedule = Schedule::from_str(&cron_expr)
            .map_err(|e| SchedulerError::InvalidCron(e.to_string()))?;

        // Build a dispatch closure that calls the factory and enqueues the resulting job
        let dispatch: DispatchFn = Arc::new(move |manager: Arc<QueueManager>| {
            let job = job_factory();
            Box::pin(async move {
                manager
                    .dispatch(job)
                    .await
                    .map(|_| ())
                    .map_err(SchedulerError::QueueError)
            })
        });

        let scheduled = ScheduledJob {
            schedule,
            dispatch,
            name: name.to_string(),
        };

        self.schedules.push(scheduled);

        tracing::info!(
            name = %name,
            cron = %cron_expr,
            "Scheduled job"
        );

        Ok(())
    }

    /// Start the scheduler
    ///
    /// The scheduler dispatches occurrences after startup. If polling is late,
    /// multiple missed occurrences of one job are coalesced into one attempt.
    pub async fn start(&mut self) -> Result<(), SchedulerError> {
        if self.handle.is_some() {
            return Err(SchedulerError::InvalidCron(
                "Scheduler already running".into(),
            ));
        }

        tracing::info!(schedules = self.schedules.len(), "Starting job scheduler");

        let started_at = Timestamp::now();
        let schedules = self
            .schedules
            .iter()
            .cloned()
            .map(|job| PendingJob::new(job, started_at))
            .collect();
        let queue_manager = Arc::clone(&self.queue_manager);
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        let handle = tokio::spawn(async move {
            Self::run_scheduler(schedules, queue_manager, &mut shutdown_rx).await;
        });

        self.handle = Some(handle);

        Ok(())
    }

    /// Run the scheduler loop
    async fn run_scheduler(
        mut schedules: Vec<PendingJob>,
        queue_manager: Arc<QueueManager>,
        shutdown_rx: &mut broadcast::Receiver<()>,
    ) {
        let mut ticks = tokio::time::interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.recv() => break,
                _ = ticks.tick() => {
                    let now = Timestamp::now();
                    for scheduled in &mut schedules {
                        scheduled.dispatch_due(now, &queue_manager).await;
                    }
                }
            }
        }

        tracing::info!("Scheduler stopped");
    }

    /// Graceful shutdown
    pub async fn shutdown(self) -> Result<(), SchedulerError> {
        tracing::info!("Shutting down scheduler");

        // Signal scheduler to stop
        let _ = self.shutdown_tx.send(());

        // Wait for scheduler to finish
        if let Some(handle) = self.handle {
            handle
                .await
                .map_err(|e| SchedulerError::InvalidCron(format!("Shutdown error: {}", e)))?;
        }

        tracing::info!("Scheduler shutdown complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JobContext;
    use async_trait::async_trait;

    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestJob {
        queue: String,
    }

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self, _ctx: JobContext) -> crate::JobResult {
            Ok(())
        }

        fn queue(&self) -> &str {
            &self.queue
        }
    }

    #[test]
    fn test_schedule_parsing() {
        // Valid cron expressions (cron crate uses 6 fields: sec min hour day month dayofweek)
        assert!(Schedule::from_str("0 0 0 * * *").is_ok()); // Daily at midnight
        assert!(Schedule::from_str("0 */15 * * * *").is_ok()); // Every 15 minutes
        assert!(Schedule::from_str("0 0 9 * * Mon").is_ok()); // Every Monday at 9am

        // Invalid cron expression
        assert!(Schedule::from_str("invalid").is_err());
    }

    #[tokio::test]
    async fn test_scheduler_creation() {
        let manager = QueueManager::new("redis://localhost:6379").await.unwrap();

        let mut scheduler = Scheduler::new(manager);

        scheduler
            .schedule("0 0 * * *", "test-job", || TestJob {
                queue: "test".into(),
            })
            .unwrap();

        let started_at = "2026-01-01T23:59:00Z".parse::<Timestamp>().unwrap();
        let pending = PendingJob::new(scheduler.schedules[0].clone(), started_at);
        assert_eq!(
            pending.next_due,
            "2026-01-02T00:00:00Z".parse::<Timestamp>().ok()
        );
    }

    #[tokio::test]
    async fn late_polls_coalesce_occurrences_without_retrying_a_failed_enqueue() {
        let manager = Arc::new(QueueManager::new("redis://localhost:6379").await.unwrap());
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&attempts);
        let job = ScheduledJob {
            name: "test".into(),
            schedule: Schedule::from_str("*/5 * * * * *").unwrap(),
            dispatch: Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Box::pin(async { Err(SchedulerError::InvalidCron("test failure".into())) })
            }),
        };
        let start = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let mut pending = PendingJob::new(job, start);

        for (second, expected_attempts) in [(4, 0), (12, 1), (12, 1), (9, 1), (15, 2)] {
            pending
                .dispatch_due(start + jiff::SignedDuration::from_secs(second), &manager)
                .await;
            assert_eq!(attempts.load(Ordering::Relaxed), expected_attempts);
        }
    }

    #[tokio::test]
    #[ignore = "requires RF_JOBS_SCHEDULER_TEST_REDIS_URL pointing to an isolated Redis instance"]
    async fn scheduler_enqueues_a_job_once_at_a_due_poll() {
        let url = std::env::var("RF_JOBS_SCHEDULER_TEST_REDIS_URL").unwrap();
        let mut scheduler = Scheduler::new(QueueManager::new(&url).await.unwrap());
        let queue = format!("scheduler-test-{}", uuid::Uuid::new_v4());
        let job_queue = queue.clone();
        scheduler
            .schedule("* * * * * *", "test", move || TestJob {
                queue: job_queue.clone(),
            })
            .unwrap();

        let start = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let mut pending = PendingJob::new(scheduler.schedules[0].clone(), start);
        pending.dispatch_due(start, &scheduler.queue_manager).await;
        assert_eq!(scheduler.queue_manager.size(&queue).await.unwrap(), 0);

        let late = start + jiff::SignedDuration::from_secs(3);
        pending.dispatch_due(late, &scheduler.queue_manager).await;
        pending.dispatch_due(late, &scheduler.queue_manager).await;
        let payload = scheduler
            .queue_manager
            .pop_nowait(&queue)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(payload.queue, queue);
        assert_eq!(scheduler.queue_manager.size(&queue).await.unwrap(), 0);
    }
}
