//! # rf-scheduler: Cron-like Task Scheduling for RustForge
//!
//! Provides scheduled task execution with cron expressions and simple intervals.
//!
//! ## Features
//!
//! - **Cron Expressions**: Full cron syntax support
//! - **Simple Intervals**: Hourly, daily, weekly shortcuts
//! - **Fluent API**: Chainable schedule building
//! - **Overlap Prevention**: Prevent concurrent task execution
//! - **Error Handling**: Task error reporting
//! - **Async Tasks**: Full async/await support
//!
//! ## Quick Start
//!
//! ```no_run
//! use rf_scheduler::{Scheduler, Task};
//! use async_trait::async_trait;
//!
//! struct CleanupTask;
//!
//! #[async_trait]
//! impl Task for CleanupTask {
//!     async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//!         println!("Running cleanup...");
//!         Ok(())
//!     }
//!
//!     fn name(&self) -> &str {
//!         "cleanup"
//!     }
//! }
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let scheduler = Scheduler::new();
//!
//! // Cron: Every day at midnight
//! scheduler.schedule("0 0 * * *", CleanupTask).await?;
//!
//! // Simple: Every hour
//! scheduler.hourly(CleanupTask).await?;
//!
//! // Fluent API: Weekdays at 9 AM
//! scheduler.schedule_builder()
//!     .at("09:00")
//!     .weekdays()
//!     .schedule(&scheduler, CleanupTask)
//!     .await?;
//!
//! // scheduler.start().await?;
//! # Ok(())
//! # }
//! ```

use async_trait::async_trait;
use jiff::Timestamp;
use jiff_cron::Schedule;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{interval, Duration, MissedTickBehavior};

pub use thiserror::Error;

pub mod fluent;
pub use fluent::TaskBuilder;

/// Scheduler errors
#[derive(Debug, Error)]
pub enum SchedulerError {
    #[error("Invalid cron expression: {0}")]
    InvalidCron(String),

    #[error("Task execution failed: {0}")]
    TaskFailed(String),

    #[error("Task already running: {0}")]
    TaskRunning(String),
}

/// Result type for scheduler operations
pub type SchedulerResult<T> = Result<T, SchedulerError>;

/// Task trait for scheduled tasks
#[async_trait]
pub trait Task: Send + Sync {
    /// Execute the task
    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// Get task name
    fn name(&self) -> &str;

    /// Prevent task overlap (default: true)
    fn prevent_overlap(&self) -> bool {
        true
    }
}

struct ScheduledTask {
    schedule: Schedule,
    task: Arc<dyn Task>,
    next_due: Option<Timestamp>,
}

type RunningTasks = Arc<std::sync::Mutex<HashMap<String, usize>>>;

/// Tracks execution by name, including when a spawned task panics or is cancelled.
struct RunningTask {
    tasks: RunningTasks,
    name: String,
}

impl RunningTask {
    fn claim(tasks: &RunningTasks, task: &dyn Task) -> Option<Self> {
        let name = task.name().to_owned();
        let prevent_overlap = task.prevent_overlap();
        let mut running = tasks.lock().expect("running task registry poisoned");
        let count = running.entry(name.clone()).or_default();
        if prevent_overlap && *count > 0 {
            return None;
        }
        *count += 1;
        Some(Self {
            tasks: Arc::clone(tasks),
            name,
        })
    }
}

impl Drop for RunningTask {
    fn drop(&mut self) {
        let mut running = self.tasks.lock().expect("running task registry poisoned");
        if let Some(count) = running.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.name);
            }
        }
    }
}

/// Task scheduler
pub struct Scheduler {
    tasks: Arc<Mutex<Vec<ScheduledTask>>>,
    running_tasks: RunningTasks,
}

impl Scheduler {
    /// Create new scheduler
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(Vec::new())),
            running_tasks: RunningTasks::default(),
        }
    }

    /// Schedule a UTC task. Five-field expressions default to second zero.
    /// Seconds-first expressions and cron aliases are also supported. Weekday
    /// numbers follow the cron crate (1 = Sunday); names such as `MON` also work.
    pub async fn schedule(&self, cron: &str, task: impl Task + 'static) -> SchedulerResult<()> {
        // Add seconds field if not present (cron crate requires 6 fields)
        let cron_expr = if cron.split_whitespace().count() == 5 {
            format!("0 {}", cron)
        } else {
            cron.to_string()
        };

        let schedule = Schedule::from_str(&cron_expr)
            .map_err(|e| SchedulerError::InvalidCron(e.to_string()))?;

        let scheduled = ScheduledTask {
            schedule,
            task: Arc::new(task),
            next_due: None,
        };

        let mut tasks = self.tasks.lock().await;
        tasks.push(scheduled);

        Ok(())
    }

    /// Schedule task to run every hour
    pub async fn hourly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 * * * *", task).await
    }

    /// Schedule task to run daily at specific time (HH:MM format)
    pub async fn daily_at(&self, time: &str, task: impl Task + 'static) -> SchedulerResult<()> {
        let parts: Vec<&str> = time.split(':').collect();
        if parts.len() != 2 {
            return Err(SchedulerError::InvalidCron(
                "Time must be in HH:MM format".to_string(),
            ));
        }

        let cron = format!("{} {} * * *", parts[1], parts[0]);
        self.schedule(&cron, task).await
    }

    /// Schedule task to run daily
    pub async fn daily(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.daily_at("00:00", task).await
    }

    /// Schedule task to run weekly on Sunday at midnight
    pub async fn weekly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 0 * * SUN", task).await
    }

    /// Schedule task to run monthly on the 1st at midnight
    pub async fn monthly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 0 1 * *", task).await
    }

    /// Schedule task to run every N minutes
    pub async fn every_minutes(
        &self,
        minutes: u32,
        task: impl Task + 'static,
    ) -> SchedulerResult<()> {
        let cron = format!("*/{} * * * *", minutes);
        self.schedule(&cron, task).await
    }

    /// Schedule task to run every N hours
    pub async fn every_hours(&self, hours: u32, task: impl Task + 'static) -> SchedulerResult<()> {
        let cron = format!("0 */{} * * *", hours);
        self.schedule(&cron, task).await
    }

    /// Create a fluent task builder
    pub fn schedule_builder(&self) -> TaskBuilder {
        TaskBuilder::new()
    }

    /// Get the number of scheduled tasks
    pub async fn task_count(&self) -> usize {
        let tasks = self.tasks.lock().await;
        tasks.len()
    }

    /// Start scheduling occurrences after startup.
    ///
    /// If a poll is late, dispatch at most one occurrence per task for that
    /// poll. Overlapping occurrences are skipped when the task requests overlap
    /// prevention. Task failures are logged and do not retry the same occurrence.
    pub async fn start(self) -> SchedulerResult<()> {
        self.initialize_schedule(Timestamp::now()).await;
        let mut ticks = interval(Duration::from_secs(1));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            ticks.tick().await;
            self.dispatch_due(Timestamp::now()).await;
        }
    }

    async fn initialize_schedule(&self, started_at: Timestamp) {
        for scheduled in self.tasks.lock().await.iter_mut() {
            scheduled.next_due = scheduled
                .schedule
                .after(started_at.to_zoned(jiff::tz::TimeZone::UTC))
                .next()
                .map(|due| due.timestamp());
        }
    }

    async fn dispatch_due(&self, now: Timestamp) {
        for scheduled in self.tasks.lock().await.iter_mut() {
            let Some(due_at) = scheduled.next_due.filter(|due_at| *due_at <= now) else {
                continue;
            };

            // Advance even when an overlapping run prevents this occurrence.
            scheduled.next_due = scheduled
                .schedule
                .after(now.to_zoned(jiff::tz::TimeZone::UTC))
                .next()
                .map(|due| due.timestamp());
            let Some(running) = RunningTask::claim(&self.running_tasks, &*scheduled.task) else {
                tracing::warn!(task = scheduled.task.name(), %due_at, "Scheduled occurrence skipped because the task is still running");
                continue;
            };

            let task = Arc::clone(&scheduled.task);
            tokio::spawn(async move {
                run_task(task, running, due_at).await;
            });
        }
    }
}

async fn run_task(task: Arc<dyn Task>, running: RunningTask, due_at: Timestamp) {
    let task_name = &running.name;
    tracing::info!(task = %task_name, %due_at, "Running scheduled task");

    #[cfg(feature = "metrics")]
    let _timer = rf_metrics::SCHEDULER_TASK_DURATION
        .with_label_values(&[task_name])
        .start_timer();

    match task.run().await {
        Ok(()) => {
            tracing::info!(task = %task_name, %due_at, "Scheduled task completed");
            #[cfg(feature = "metrics")]
            rf_metrics::SCHEDULER_TASKS_EXECUTED.inc();
        }
        Err(error) => {
            tracing::error!(task = %task_name, %due_at, %error, "Scheduled task failed");
            #[cfg(feature = "metrics")]
            rf_metrics::SCHEDULER_TASKS_FAILED.inc();
        }
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::SignedDuration;
    use tokio::sync::{mpsc, Semaphore};

    struct TestTask {
        name: String,
    }

    #[async_trait]
    impl Task for TestTask {
        async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            Ok(())
        }

        fn name(&self) -> &str {
            &self.name
        }
    }

    #[tokio::test]
    async fn test_schedule_creation() {
        let scheduler = Scheduler::new();
        let task = TestTask {
            name: "test".to_string(),
        };

        assert!(scheduler.schedule("0 * * * *", task).await.is_ok());
    }

    #[tokio::test]
    async fn test_invalid_cron() {
        let scheduler = Scheduler::new();
        let task = TestTask {
            name: "test".to_string(),
        };

        assert!(scheduler.schedule("invalid", task).await.is_err());
    }

    #[tokio::test]
    async fn test_daily_at() {
        let scheduler = Scheduler::new();
        let task = TestTask {
            name: "test".to_string(),
        };

        assert!(scheduler.daily_at("02:30", task).await.is_ok());
    }

    #[tokio::test]
    async fn test_shortcuts() {
        let scheduler = Scheduler::new();

        assert!(scheduler
            .hourly(TestTask {
                name: "hourly".to_string(),
            })
            .await
            .is_ok());

        assert!(scheduler
            .daily(TestTask {
                name: "daily".to_string(),
            })
            .await
            .is_ok());
    }

    struct ObservedTask {
        started: mpsc::UnboundedSender<()>,
        permits: Arc<Semaphore>,
        prevent_overlap: bool,
    }

    #[async_trait]
    impl Task for ObservedTask {
        async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            self.started.send(())?;
            self.permits.acquire().await?.forget();
            Ok(())
        }

        fn name(&self) -> &str {
            "observed"
        }

        fn prevent_overlap(&self) -> bool {
            self.prevent_overlap
        }
    }

    #[tokio::test]
    async fn delayed_seconds_poll_runs_once_and_skips_overlapping_occurrences() {
        let scheduler = Scheduler::new();
        let (sender, mut started) = mpsc::unbounded_channel();
        let permits = Arc::new(Semaphore::new(0));
        scheduler
            .schedule(
                "*/5 * * * * *",
                ObservedTask {
                    started: sender,
                    permits: Arc::clone(&permits),
                    prevent_overlap: true,
                },
            )
            .await
            .unwrap();
        let start = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        scheduler.initialize_schedule(start).await;

        scheduler
            .dispatch_due(start + SignedDuration::from_secs(4))
            .await;
        assert!(scheduler.running_tasks.lock().unwrap().is_empty());

        let late = start + SignedDuration::from_secs(12);
        scheduler.dispatch_due(late).await;
        assert_eq!(started.recv().await, Some(()));
        scheduler.dispatch_due(late).await;
        scheduler
            .dispatch_due(start + SignedDuration::from_secs(9))
            .await;
        scheduler
            .dispatch_due(start + SignedDuration::from_secs(15))
            .await;
        assert_eq!(
            scheduler.running_tasks.lock().unwrap().get("observed"),
            Some(&1)
        );
        assert_eq!(
            scheduler.tasks.lock().await[0].next_due,
            Some(start + SignedDuration::from_secs(20))
        );
        permits.add_permits(1);
    }

    #[tokio::test]
    async fn fluent_weekdays_use_the_named_utc_days() {
        let scheduler = Scheduler::new();
        let (sender, mut started) = mpsc::unbounded_channel();
        scheduler
            .schedule_builder()
            .at("09:00")
            .weekdays()
            .schedule(
                &scheduler,
                ObservedTask {
                    started: sender,
                    permits: Arc::new(Semaphore::new(1)),
                    prevent_overlap: false,
                },
            )
            .await
            .unwrap();

        let sunday = "2026-01-04T08:00:00Z".parse::<Timestamp>().unwrap();
        let monday_due = "2026-01-05T09:00:00Z".parse::<Timestamp>().unwrap();
        scheduler.initialize_schedule(sunday).await;
        assert_eq!(scheduler.tasks.lock().await[0].next_due, Some(monday_due));
        scheduler
            .dispatch_due(sunday + SignedDuration::from_hours(2))
            .await;
        assert!(scheduler.running_tasks.lock().unwrap().is_empty());
        scheduler.dispatch_due(monday_due).await;
        assert_eq!(started.recv().await, Some(()));
    }

    #[tokio::test]
    async fn allowing_overlap_does_not_repeat_an_occurrence() {
        let scheduler = Scheduler::new();
        let (sender, mut started) = mpsc::unbounded_channel();
        let permits = Arc::new(Semaphore::new(0));
        scheduler
            .schedule(
                "* * * * * *",
                ObservedTask {
                    started: sender,
                    permits: Arc::clone(&permits),
                    prevent_overlap: false,
                },
            )
            .await
            .unwrap();
        let start = "2026-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let first_poll = start + SignedDuration::from_secs(3);
        scheduler.initialize_schedule(start).await;

        scheduler.dispatch_due(first_poll).await;
        scheduler.dispatch_due(first_poll).await;
        assert_eq!(
            scheduler.running_tasks.lock().unwrap().get("observed"),
            Some(&1)
        );
        assert_eq!(started.recv().await, Some(()));

        scheduler
            .dispatch_due(first_poll + SignedDuration::from_secs(1))
            .await;
        assert_eq!(
            scheduler.running_tasks.lock().unwrap().get("observed"),
            Some(&2)
        );
        assert_eq!(started.recv().await, Some(()));
        permits.add_permits(2);
    }

    #[test]
    fn same_name_run_claims_track_each_concurrent_run() {
        let tasks = RunningTasks::default();
        let (sender, _started) = mpsc::unbounded_channel();
        let mut task = ObservedTask {
            started: sender,
            permits: Arc::new(Semaphore::new(0)),
            prevent_overlap: false,
        };
        let first = RunningTask::claim(&tasks, &task).unwrap();
        let second = RunningTask::claim(&tasks, &task).unwrap();
        drop(first);
        task.prevent_overlap = true;
        assert!(RunningTask::claim(&tasks, &task).is_none());
        drop(second);
        assert!(RunningTask::claim(&tasks, &task).is_some());
    }
}
