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
//! - **Error Handling**: Failed and panicking tasks are reported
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
pub use jiff::tz::TimeZone;
use jiff::Timestamp;
use jiff_cron::{Schedule, TimeUnitSpec};
use std::{
    collections::HashMap,
    future::{poll_fn, Future},
    panic::{catch_unwind, AssertUnwindSafe},
    pin::{pin, Pin},
    str::FromStr,
    sync::{Arc, Mutex},
    task::Poll,
};
use tokio::{
    sync::{watch, Mutex as AsyncMutex},
    task::JoinSet,
    time::{interval, Duration, MissedTickBehavior},
};

#[cfg(feature = "redis-locks")]
mod redis_locks;
#[cfg(feature = "redis-locks")]
pub use redis_locks::RedisLockConfig;

pub use thiserror::Error;

pub mod fluent;
pub use fluent::TaskBuilder;

#[cfg(feature = "process-tasks")]
pub mod process_task;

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

/// Result of a particular scheduled occurrence.
#[derive(Debug)]
pub struct TaskRun {
    pub name: String,
    pub scheduled_for: Timestamp,
    pub outcome: TaskRunOutcome,
}

/// A snapshot of one registered task's schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledTaskInfo {
    pub name: String,
    pub expression: String,
    pub timezone: String,
    /// Earliest cron occurrence strictly after the listing time, in the task's timezone.
    pub next_run: Option<jiff::Zoned>,
}

#[derive(Debug)]
pub enum TaskRunOutcome {
    Completed,
    Skipped(TaskSkipReason),
    Failed(SchedulerError),
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskSkipReason {
    Condition,
    Overlapping,
    RedisClaimUnavailable,
    Paused,
}

type TaskCondition = Box<dyn Fn(&jiff::Zoned) -> bool + Send + Sync>;
type TaskHook = Box<
    dyn Fn(Timestamp) -> Pin<Box<dyn Future<Output = SchedulerResult<()>> + Send>> + Send + Sync,
>;

#[derive(Default)]
pub(crate) struct TaskHooks {
    pub(crate) before: Vec<TaskHook>,
    pub(crate) after: Vec<TaskHook>,
    pub(crate) success: Vec<TaskHook>,
    pub(crate) failure: Vec<TaskHook>,
}

#[derive(Default)]
pub(crate) struct TaskOptions {
    pub(crate) prevent_overlap: Option<bool>,
    pub(crate) even_when_paused: bool,
    pub(crate) timezone: Option<TimeZone>,
    pub(crate) on_one_server: bool,
    pub(crate) conditions: Vec<TaskCondition>,
    pub(crate) hooks: TaskHooks,
}

struct RegisteredTask {
    task: Box<dyn Task>,
    name: String,
    timezone: TimeZone,
    prevent_overlap: bool,
    even_when_paused: bool,
    #[cfg(feature = "redis-locks")]
    on_one_server: bool,
    conditions: Vec<TaskCondition>,
    hooks: TaskHooks,
}

struct ScheduledTask {
    expression: String,
    schedule: Schedule,
    task: Arc<RegisteredTask>,
    minute_resolution: bool,
    last_observed: Option<i64>,
}

impl ScheduledTask {
    fn next_due(&mut self, now: Timestamp) -> Option<Timestamp> {
        let timestamp = now.as_second();
        let current = if self.minute_resolution {
            timestamp.div_euclid(60) * 60
        } else {
            timestamp
        };
        let previous = self.last_observed.unwrap_or(current - 1);
        if current <= previous {
            return None;
        }
        self.last_observed = Some(current);
        let earliest = if self.minute_resolution {
            current
        } else {
            (previous + 1).max(current - 60)
        };
        // Evaluate actual UTC occurrences against local clock fields. An
        // ambiguous local hour has two distinct UTC slots, while any local
        // time skipped by the spring transition has no candidate.
        (earliest..=current)
            .rev()
            .filter_map(|timestamp| Timestamp::from_second(timestamp).ok())
            .find(|slot| {
                self.schedule
                    .includes(slot.to_zoned(self.task.timezone.clone()))
            })
    }
}

/// Find a future occurrence over consecutive fixed-offset IANA segments.
/// A nonexistent local time has no candidate. The two segments around a
/// repeated local hour each get an independent chance to return a UTC slot.
fn next_cron_run(
    schedule: &Schedule,
    timezone: &TimeZone,
    after: Timestamp,
) -> Option<jiff::Zoned> {
    let last_year = i16::try_from(schedule.years().iter().next_back()?).ok()?;
    let horizon = TimeZone::UTC
        .to_timestamp(jiff::civil::DateTime::new(last_year.checked_add(1)?, 1, 2, 0, 0, 0, 0).ok()?)
        .ok()?;
    let mut transitions = timezone.following(after).peekable();
    let mut anchor = after;
    let mut offset = timezone.to_offset(after);

    while anchor < horizon {
        let end = transitions.peek().map(|transition| transition.timestamp());
        let fixed = anchor.to_zoned(TimeZone::fixed(offset));
        if let Some(candidate) = schedule.after(fixed).next() {
            if end.is_none_or(|end| candidate.timestamp() < end) {
                return Some(candidate);
            }
        }
        let transition = transitions.next()?;
        anchor = Timestamp::from_second(transition.timestamp().as_second().checked_sub(1)?).ok()?;
        offset = transition.offset();
    }
    None
}

type Running = Arc<Mutex<HashMap<String, usize>>>;

struct RunningGuard {
    running: Running,
    name: String,
}

impl RunningGuard {
    fn acquire(running: &Running, name: &str, prevent_overlap: bool) -> Option<Self> {
        let mut tasks = running.lock().unwrap();
        let count = tasks.entry(name.to_owned()).or_default();
        if prevent_overlap && *count != 0 {
            return None;
        }
        *count += 1;
        Some(Self {
            running: Arc::clone(running),
            name: name.to_owned(),
        })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut tasks = self.running.lock().unwrap();
        if let Some(count) = tasks.get_mut(&self.name) {
            *count -= 1;
            if *count == 0 {
                tasks.remove(&self.name);
            }
        }
    }
}

/// Task scheduler
pub struct Scheduler {
    tasks: AsyncMutex<Vec<ScheduledTask>>,
    running: Running,
    #[cfg(feature = "redis-locks")]
    redis: Option<Arc<redis_locks::RedisLocks>>,
}

impl Scheduler {
    /// Create a scheduler with process-local overlap protection.
    pub fn new() -> Self {
        Self {
            tasks: AsyncMutex::new(Vec::new()),
            running: Running::default(),
            #[cfg(feature = "redis-locks")]
            redis: None,
        }
    }

    /// Use Redis for cross-process overlap protection and one-server scheduling.
    #[cfg(feature = "redis-locks")]
    pub async fn with_redis_locking(
        mut self,
        redis_url: &str,
        config: RedisLockConfig,
    ) -> SchedulerResult<Self> {
        self.redis = Some(Arc::new(
            redis_locks::RedisLocks::connect(redis_url, config).await?,
        ));
        Ok(self)
    }

    /// Register a task using five-field cron or six-field cron with seconds.
    pub async fn schedule(&self, cron: &str, task: impl Task + 'static) -> SchedulerResult<()> {
        self.register(cron, task, None, TaskOptions::default())
            .await
    }

    /// Register a task in an IANA timezone. Results record its UTC occurrence.
    pub async fn schedule_in(
        &self,
        cron: &str,
        timezone: TimeZone,
        task: impl Task + 'static,
    ) -> SchedulerResult<()> {
        self.register(
            cron,
            task,
            None,
            TaskOptions {
                timezone: Some(timezone),
                ..TaskOptions::default()
            },
        )
        .await
    }

    pub(crate) async fn register(
        &self,
        cron: &str,
        task: impl Task + 'static,
        name: Option<String>,
        options: TaskOptions,
    ) -> SchedulerResult<()> {
        let schedule = parse_cron(cron)?;
        if options.on_one_server && !self.has_redis() {
            return Err(SchedulerError::TaskFailed(
                "on_one_server requires a scheduler configured with Redis locking".into(),
            ));
        }
        let name = name.unwrap_or_else(|| task.name().into());
        if name.trim().is_empty() || name.chars().any(char::is_control) {
            return Err(SchedulerError::TaskFailed(
                "Invalid scheduled task name".into(),
            ));
        }
        let prevent_overlap = options
            .prevent_overlap
            .unwrap_or_else(|| task.prevent_overlap());
        let seconds = schedule.seconds();
        let minute_resolution = seconds.count() == 1 && seconds.includes(0);
        self.tasks.lock().await.push(ScheduledTask {
            expression: cron.to_owned(),
            schedule,
            task: Arc::new(RegisteredTask {
                task: Box::new(task),
                name,
                timezone: options.timezone.unwrap_or(TimeZone::UTC),
                prevent_overlap,
                even_when_paused: options.even_when_paused,
                #[cfg(feature = "redis-locks")]
                on_one_server: options.on_one_server,
                conditions: options.conditions,
                hooks: options.hooks,
            }),
            minute_resolution,
            last_observed: None,
        });
        Ok(())
    }

    fn has_redis(&self) -> bool {
        #[cfg(feature = "redis-locks")]
        {
            self.redis.is_some()
        }
        #[cfg(not(feature = "redis-locks"))]
        {
            false
        }
    }

    /// Schedule task to run every hour.
    pub async fn hourly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 * * * *", task).await
    }

    /// Schedule task to run daily at a specific UTC time (HH:MM).
    pub async fn daily_at(&self, time: &str, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule_builder().at(time).schedule(self, task).await
    }

    /// Schedule task to run daily.
    pub async fn daily(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.daily_at("00:00", task).await
    }

    /// Schedule task to run weekly on Sunday at midnight.
    pub async fn weekly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 0 * * SUN", task).await
    }

    /// Schedule task to run monthly on the first at midnight.
    pub async fn monthly(&self, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule("0 0 1 * *", task).await
    }

    /// Schedule task to run every N minutes.
    pub async fn every_minutes(
        &self,
        minutes: u32,
        task: impl Task + 'static,
    ) -> SchedulerResult<()> {
        self.schedule(&format!("*/{minutes} * * * *"), task).await
    }

    /// Schedule task to run every N hours.
    pub async fn every_hours(&self, hours: u32, task: impl Task + 'static) -> SchedulerResult<()> {
        self.schedule(&format!("0 */{hours} * * *"), task).await
    }

    /// Create a fluent task builder.
    pub fn schedule_builder(&self) -> TaskBuilder {
        TaskBuilder::new()
    }

    /// Get the number of scheduled tasks.
    pub async fn task_count(&self) -> usize {
        self.tasks.lock().await.len()
    }

    /// Return the actual registered task definitions in registration order.
    pub async fn tasks(&self) -> Vec<ScheduledTaskInfo> {
        self.tasks_at(Timestamp::now()).await
    }

    /// Inspect schedules from a fixed clock instant without evaluating runtime conditions.
    pub async fn tasks_at(&self, after: Timestamp) -> Vec<ScheduledTaskInfo> {
        self.tasks
            .lock()
            .await
            .iter()
            .map(|entry| ScheduledTaskInfo {
                name: entry.task.name.clone(),
                expression: entry.expression.clone(),
                next_run: next_cron_run(&entry.schedule, &entry.task.timezone, after),
                timezone: entry
                    .task
                    .timezone
                    .iana_name()
                    .map(str::to_owned)
                    .unwrap_or_else(|| match entry.task.timezone.to_fixed_offset() {
                        Ok(offset) if offset.seconds() == 0 => "UTC".to_owned(),
                        Ok(offset) => offset.to_string(),
                        Err(_) => "Custom".to_owned(),
                    }),
            })
            .collect()
    }

    /// Run the scheduler until its future is cancelled.
    pub async fn start(self) -> SchedulerResult<()> {
        self.start_until(std::future::pending()).await
    }

    /// Stop taking new tasks when shutdown resolves, cancel in-flight tasks,
    /// and wait for their lock cleanup.
    pub async fn start_until(self, shutdown: impl Future<Output = ()>) -> SchedulerResult<()> {
        self.run_until(shutdown, Timestamp::now).await
    }

    /// Run under operator pause control. A pause leaves active tasks running.
    pub async fn start_controlled_until(
        self,
        shutdown: impl Future<Output = ()>,
        is_paused: impl Fn() -> bool,
    ) -> SchedulerResult<()> {
        self.run_controlled_until(shutdown, Timestamp::now, is_paused)
            .await
    }

    /// Run a shared scheduler until shutdown, draining its active tasks.
    pub async fn work_until(&self, shutdown: impl Future<Output = ()>) -> SchedulerResult<()> {
        self.run_controlled_until(shutdown, Timestamp::now, || false)
            .await
    }

    /// Evaluate due occurrences once and wait for their outcomes.
    ///
    /// Register tasks before calling this method. The same scheduler does not
    /// attempt an occurrence twice, even when calls overlap. Results arrive in
    /// completion order. An empty vector means nothing was due. Use
    /// [`Self::start_until`] to keep evaluating sub-minute occurrences.
    pub async fn run_due(&self) -> SchedulerResult<Vec<TaskRun>> {
        self.run_due_at(Timestamp::now()).await
    }

    /// Run a cron invocation for the current minute. If no sub-minute task is
    /// eligible, return after the initial tasks complete. A shutdown request
    /// stops scheduling and cancels active async tasks, then waits for cleanup.
    pub async fn run_minute_until(
        &self,
        shutdown: impl Future<Output = ()>,
    ) -> SchedulerResult<Vec<TaskRun>> {
        self.run_minute(shutdown, Timestamp::now).await
    }

    /// Evaluate the current minute under operator pause control.
    pub async fn run_minute_controlled_until(
        &self,
        shutdown: impl Future<Output = ()>,
        is_paused: impl Fn() -> bool,
    ) -> SchedulerResult<Vec<TaskRun>> {
        self.run_controlled_minute(shutdown, Timestamp::now, is_paused)
            .await
    }

    async fn run_minute(
        &self,
        shutdown: impl Future<Output = ()>,
        now: impl Fn() -> Timestamp,
    ) -> SchedulerResult<Vec<TaskRun>> {
        self.run_controlled_minute(shutdown, now, || false).await
    }

    async fn run_controlled_minute(
        &self,
        shutdown: impl Future<Output = ()>,
        now: impl Fn() -> Timestamp,
        is_paused: impl Fn() -> bool,
    ) -> SchedulerResult<Vec<TaskRun>> {
        let started = now();
        let minute = started.as_second().div_euclid(60);
        let minute_end = (minute + 1) * 60;
        let repeating = self.tasks.lock().await.iter().any(|entry| {
            !entry.minute_resolution
                && (started.as_second()..minute_end).any(|second| {
                    Timestamp::from_second(second)
                        .ok()
                        .map(|slot| slot.to_zoned(entry.task.timezone.clone()))
                        .is_some_and(|slot| entry.schedule.includes(slot))
                })
        });
        let mut shutdown = pin!(shutdown);
        let (stop, _) = watch::channel(false);
        let mut jobs = JoinSet::new();
        let mut ticks = interval(Duration::from_millis(200));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(Vec::new()),
            _ = ticks.tick() => self.launch_due(started, &stop, &mut jobs, is_paused()).await,
        }

        let mut scheduling = repeating;
        let mut cancelled = false;
        let mut outcomes = Vec::new();
        while scheduling || !jobs.is_empty() {
            tokio::select! {
                biased;
                _ = &mut shutdown, if !cancelled => {
                    scheduling = false;
                    cancelled = true;
                    stop.send_replace(true);
                }
                Some(result) = jobs.join_next(), if !jobs.is_empty() => {
                    outcomes.push(result.map_err(|_| {
                        SchedulerError::TaskFailed("Scheduled task runner ended unexpectedly".into())
                    })?);
                }
                _ = ticks.tick(), if scheduling => {
                    let instant = now();
                    scheduling = instant.as_second().div_euclid(60) == minute;
                    if scheduling {
                        self.launch_due(instant, &stop, &mut jobs, is_paused()).await;
                    }
                }
            }
        }
        Ok(outcomes)
    }

    /// Evaluate a supplied UTC instant, for applications with an injected
    /// clock or deterministic scheduling tests.
    pub async fn run_due_at(&self, now: Timestamp) -> SchedulerResult<Vec<TaskRun>> {
        let (stop, _) = watch::channel(false);
        let mut jobs = JoinSet::new();
        self.launch_due(now, &stop, &mut jobs, false).await;
        let mut outcomes = Vec::new();
        while let Some(result) = jobs.join_next().await {
            outcomes.push(result.map_err(|_| {
                SchedulerError::TaskFailed("Scheduled task runner ended unexpectedly".into())
            })?);
        }
        Ok(outcomes)
    }

    async fn run_until(
        self,
        shutdown: impl Future<Output = ()>,
        now: impl Fn() -> Timestamp,
    ) -> SchedulerResult<()> {
        self.run_controlled_until(shutdown, now, || false).await
    }

    async fn run_controlled_until(
        &self,
        shutdown: impl Future<Output = ()>,
        now: impl Fn() -> Timestamp,
        is_paused: impl Fn() -> bool,
    ) -> SchedulerResult<()> {
        let mut jobs = JoinSet::new();
        let mut shutdown = pin!(shutdown);
        let (stop, _) = watch::channel(false);
        let mut ticks = interval(Duration::from_millis(200));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                _ = &mut shutdown => break,
                result = jobs.join_next(), if !jobs.is_empty() => {
                    if let Some(Err(error)) = result {
                        tracing::error!(%error, "Scheduled task runner ended unexpectedly");
                    }
                }
                _ = ticks.tick() => self.launch_due(now(), &stop, &mut jobs, is_paused()).await,
            }
        }

        stop.send_replace(true);
        while let Some(result) = jobs.join_next().await {
            if let Err(error) = result {
                tracing::error!(%error, "Scheduled task runner ended during shutdown");
            }
        }
        Ok(())
    }

    async fn launch_due(
        &self,
        now: Timestamp,
        stop: &watch::Sender<bool>,
        jobs: &mut JoinSet<TaskRun>,
        paused: bool,
    ) {
        for scheduled in &mut *self.tasks.lock().await {
            let Some(slot) = scheduled.next_due(now) else {
                continue;
            };
            let task = Arc::clone(&scheduled.task);
            let running = Arc::clone(&self.running);
            let cancel = stop.subscribe();
            #[cfg(feature = "redis-locks")]
            let redis = self.redis.clone();
            jobs.spawn(async move {
                let outcome = if paused && !task.even_when_paused {
                    TaskRunOutcome::Skipped(TaskSkipReason::Paused)
                } else {
                    run_occurrence(
                        &task,
                        slot,
                        &running,
                        cancel,
                        #[cfg(feature = "redis-locks")]
                        redis.as_deref(),
                    )
                    .await
                };
                report_outcome(&task.name, slot, &outcome);
                TaskRun {
                    name: task.name.clone(),
                    scheduled_for: slot,
                    outcome,
                }
            });
        }
    }
}

async fn run_occurrence(
    task: &RegisteredTask,
    slot: Timestamp,
    running: &Running,
    mut cancel: watch::Receiver<bool>,
    #[cfg(feature = "redis-locks")] redis: Option<&redis_locks::RedisLocks>,
) -> TaskRunOutcome {
    if *cancel.borrow() {
        return TaskRunOutcome::Cancelled;
    }
    match catch_unwind(AssertUnwindSafe(|| {
        let local_slot = slot.to_zoned(task.timezone.clone());
        task.conditions
            .iter()
            .all(|condition| condition(&local_slot))
    })) {
        Ok(true) => {}
        Ok(false) => return TaskRunOutcome::Skipped(TaskSkipReason::Condition),
        Err(_) => {
            return TaskRunOutcome::Failed(SchedulerError::TaskFailed(
                "Scheduled task condition panicked".into(),
            ));
        }
    }

    #[cfg(feature = "redis-locks")]
    let lease = if let Some(redis) = redis {
        match redis
            .claim(&task.name, slot, (task.prevent_overlap, task.on_one_server))
            .await
        {
            Ok(Some(lease)) => Some(lease),
            Ok(None) => return TaskRunOutcome::Skipped(TaskSkipReason::RedisClaimUnavailable),
            Err(error) => return TaskRunOutcome::Failed(error),
        }
    } else {
        None
    };

    let outcome =
        if let Some(_guard) = RunningGuard::acquire(running, &task.name, task.prevent_overlap) {
            let work = execute_with_hooks(task, slot);
            #[cfg(feature = "redis-locks")]
            let work = redis_locks::run_with_lease(lease.as_ref(), work);
            tokio::select! {
                biased;
                _ = cancel.changed() => TaskRunOutcome::Cancelled,
                result = work => match result {
                    Ok(()) => TaskRunOutcome::Completed,
                    Err(error) => TaskRunOutcome::Failed(error),
                },
            }
        } else {
            TaskRunOutcome::Skipped(TaskSkipReason::Overlapping)
        };

    #[cfg(feature = "redis-locks")]
    if let Some(lease) = lease {
        if let Err(error) = lease.release().await {
            tracing::warn!(task = %task.name, %error, "Could not release scheduler lease");
        }
    }
    outcome
}

fn report_outcome(name: &str, slot: Timestamp, outcome: &TaskRunOutcome) {
    match outcome {
        TaskRunOutcome::Completed => {
            tracing::info!(task = %name, scheduled_for = %slot, "Scheduled task completed");
            #[cfg(feature = "metrics")]
            rf_metrics::SCHEDULER_TASKS_EXECUTED.inc();
        }
        TaskRunOutcome::Failed(error) => {
            tracing::error!(task = %name, scheduled_for = %slot, %error, "Scheduled task failed");
            #[cfg(feature = "metrics")]
            rf_metrics::SCHEDULER_TASKS_FAILED.inc();
        }
        TaskRunOutcome::Skipped(reason) => {
            tracing::debug!(task = %name, scheduled_for = %slot, ?reason, "Scheduled task skipped");
        }
        TaskRunOutcome::Cancelled => {
            tracing::debug!(task = %name, scheduled_for = %slot, "Scheduled task cancelled");
        }
    }
}

async fn execute_task(task: &dyn Task, _name: &str) -> SchedulerResult<()> {
    #[cfg(feature = "metrics")]
    let _timer = rf_metrics::SCHEDULER_TASK_DURATION
        .with_label_values(&[_name])
        .start_timer();
    let mut task = pin!(async { task.run().await });
    poll_fn(
        |cx| match catch_unwind(AssertUnwindSafe(|| task.as_mut().poll(cx))) {
            Ok(poll) => poll.map(|result| {
                result.map_err(|error| SchedulerError::TaskFailed(error.to_string()))
            }),
            Err(_) => Poll::Ready(Err(SchedulerError::TaskFailed(
                "Scheduled task panicked".into(),
            ))),
        },
    )
    .await
}

async fn execute_with_hooks(task: &RegisteredTask, slot: Timestamp) -> SchedulerResult<()> {
    let primary = match run_hooks(&task.hooks.before, slot).await {
        Ok(()) => execute_task(task.task.as_ref(), &task.name).await,
        Err(error) => Err(error),
    };
    let after = run_hooks(&task.hooks.after, slot).await;
    let result = primary.and(after);
    let hooks = if result.is_ok() {
        &task.hooks.success
    } else {
        &task.hooks.failure
    };
    result.and(run_hooks(hooks, slot).await)
}

async fn run_hooks(hooks: &[TaskHook], slot: Timestamp) -> SchedulerResult<()> {
    for hook in hooks {
        let mut work = pin!(async { hook(slot).await });
        poll_fn(
            |cx| match catch_unwind(AssertUnwindSafe(|| work.as_mut().poll(cx))) {
                Ok(poll) => poll,
                Err(_) => Poll::Ready(Err(SchedulerError::TaskFailed(
                    "Scheduled task hook panicked".into(),
                ))),
            },
        )
        .await?;
    }
    Ok(())
}

fn parse_cron(expression: &str) -> SchedulerResult<Schedule> {
    let fields: Vec<_> = expression.split_whitespace().collect();
    let normalized = match fields.as_slice() {
        [minute, hour, day, month, weekdays] => {
            format!(
                "0 {minute} {hour} {day} {month} {}",
                unix_weekdays(weekdays)?
            )
        }
        _ => expression.to_owned(),
    };
    Schedule::from_str(&normalized).map_err(|error| SchedulerError::InvalidCron(error.to_string()))
}

fn unix_weekdays(field: &str) -> SchedulerResult<String> {
    const DAYS: [&str; 8] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT", "SUN"];
    let invalid = || SchedulerError::InvalidCron("Invalid Unix cron weekday".into());
    let mut normalized = Vec::new();
    for item in field.split(',') {
        let (base, step) = item
            .split_once('/')
            .map_or((item, None), |(base, step)| (base, Some(step)));
        if base.is_empty()
            || !base
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'-')
        {
            normalized.push(item.to_owned());
            continue;
        }
        let (first, last) = base
            .split_once('-')
            .map_or((base, None), |(first, last)| (first, Some(last)));
        let first: usize = first.parse().map_err(|_| invalid())?;
        let last: usize = match last {
            Some(last) => last.parse().map_err(|_| invalid())?,
            None if step.is_some() => 6,
            None => first,
        };
        let step: usize = step.map_or(Ok(1), str::parse).map_err(|_| invalid())?;
        if first > last || last > 7 || step == 0 {
            return Err(invalid());
        }
        normalized.extend((first..=last).step_by(step).map(|day| DAYS[day].to_owned()));
    }
    Ok(normalized.join(","))
}

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::{sleep, Instant};

    struct CountTask {
        starts: Arc<AtomicUsize>,
        duration: Duration,
        panic_first: bool,
    }

    #[async_trait]
    impl Task for CountTask {
        async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let count = self.starts.fetch_add(1, Ordering::SeqCst);
            assert!(!self.panic_first || count != 0, "intentional task panic");
            sleep(self.duration).await;
            Ok(())
        }

        fn name(&self) -> &str {
            "count"
        }

        fn prevent_overlap(&self) -> bool {
            false
        }
    }

    fn rfc3339(zoned: &jiff::Zoned) -> String {
        zoned
            .timestamp()
            .display_with_offset(zoned.offset())
            .to_string()
    }

    fn simulated_clock() -> impl Fn() -> Timestamp {
        let base = Timestamp::new(1_704_067_200, 0).unwrap();
        let start = Instant::now();
        move || base + jiff::SignedDuration::try_from(start.elapsed()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn cron_invocation_finishes_its_minute_and_drains_already_started_work() {
        let scheduler = Scheduler::new();
        let starts = Arc::new(AtomicUsize::new(0));
        scheduler
            .schedule_builder()
            .every_second()
            .schedule(
                &scheduler,
                CountTask {
                    starts: Arc::clone(&starts),
                    duration: Duration::from_secs(2),
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        let clock = simulated_clock();
        let began = Instant::now();
        let runs = scheduler
            .run_minute(std::future::pending(), || {
                clock() + jiff::SignedDuration::from_secs(58)
            })
            .await
            .unwrap();

        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].scheduled_for.as_second().rem_euclid(60), 58);
        assert_eq!(runs[1].scheduled_for.as_second().rem_euclid(60), 59);
        assert!(runs
            .iter()
            .all(|run| matches!(run.outcome, TaskRunOutcome::Completed)));
        assert_eq!(began.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn cron_invocation_supports_interruption_without_completion_hooks() {
        let scheduler = Scheduler::new();
        let starts = Arc::new(AtomicUsize::new(0));
        scheduler
            .schedule_builder()
            .every_second()
            .after(|_| async { panic!("cancelled tasks must not run this callback") })
            .schedule(
                &scheduler,
                CountTask {
                    starts: Arc::clone(&starts),
                    duration: Duration::from_secs(20),
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        let runs = scheduler
            .run_minute(sleep(Duration::from_millis(1250)), simulated_clock())
            .await
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 2);
        assert_eq!(runs.len(), 2);
        assert!(runs
            .iter()
            .all(|run| matches!(run.outcome, TaskRunOutcome::Cancelled)));
    }

    #[tokio::test(start_paused = true)]
    async fn cron_invocation_runs_hooks_in_order_after_failure_and_success() {
        let scheduler = Scheduler::new();
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorder = |label| {
            let events = Arc::clone(&events);
            move |slot: Timestamp| {
                let events = Arc::clone(&events);
                async move {
                    events
                        .lock()
                        .unwrap()
                        .push((label, slot.as_second().rem_euclid(60)));
                    Ok(())
                }
            }
        };
        scheduler
            .schedule_builder()
            .every_second()
            .before(recorder("before"))
            .after(recorder("after"))
            .on_success(recorder("success"))
            .on_failure(recorder("failure"))
            .schedule(&scheduler, FailsOnce(Arc::new(AtomicUsize::new(0))))
            .await
            .unwrap();
        let runs = scheduler
            .run_minute(sleep(Duration::from_millis(1250)), simulated_clock())
            .await
            .unwrap();
        assert_eq!(runs.len(), 2);
        assert!(matches!(runs[0].outcome, TaskRunOutcome::Failed(_)));
        assert!(matches!(runs[1].outcome, TaskRunOutcome::Completed));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                ("before", 0),
                ("after", 0),
                ("failure", 0),
                ("before", 1),
                ("after", 1),
                ("success", 1),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn scheduler_executes_each_due_second() {
        let scheduler = Scheduler::new();
        let starts = Arc::new(AtomicUsize::new(0));
        scheduler
            .schedule(
                "* * * * * *",
                CountTask {
                    starts: Arc::clone(&starts),
                    duration: Duration::ZERO,
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        scheduler
            .run_until(sleep(Duration::from_millis(3250)), simulated_clock())
            .await
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn scheduler_skips_overlapping_runs_and_recovers_after_panic() {
        let scheduler = Scheduler::new();
        let starts = Arc::new(AtomicUsize::new(0));
        scheduler
            .schedule_builder()
            .with_cron("* * * * * *")
            .without_overlapping()
            .schedule(
                &scheduler,
                CountTask {
                    starts: Arc::clone(&starts),
                    duration: Duration::from_millis(1500),
                    panic_first: true,
                },
            )
            .await
            .unwrap();
        scheduler
            .run_until(sleep(Duration::from_millis(3350)), simulated_clock())
            .await
            .unwrap();
        // The first run panics, slot 1 can run, slot 2 overlaps, slot 3 can run.
        assert_eq!(starts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn minute_jobs_only_run_in_their_due_minute() {
        let scheduler = Scheduler::new();
        let minute = Timestamp::new(1_704_067_200, 0).unwrap();
        let starts = Arc::new(AtomicUsize::new(0));
        for name in ["due", "late-registration"] {
            scheduler
                .schedule_builder()
                .name(name)
                .with_cron("0 * * * *")
                .schedule(
                    &scheduler,
                    CountTask {
                        starts: Arc::clone(&starts),
                        duration: Duration::ZERO,
                        panic_first: false,
                    },
                )
                .await
                .unwrap();
        }
        assert_eq!(starts.load(Ordering::SeqCst), 0);
        let later = minute + jiff::SignedDuration::from_secs(27);
        let (left, right) = tokio::join!(scheduler.run_due_at(later), scheduler.run_due_at(later));
        let outcomes: Vec<_> = left.unwrap().into_iter().chain(right.unwrap()).collect();
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes.iter().all(|run| {
            run.scheduled_for == minute && matches!(run.outcome, TaskRunOutcome::Completed)
        }));
        assert!(scheduler.run_due_at(minute).await.unwrap().is_empty());
        assert!(scheduler
            .run_due_at(minute + jiff::SignedDuration::from_mins(1))
            .await
            .unwrap()
            .is_empty());
        assert_eq!(starts.load(Ordering::SeqCst), 2);

        scheduler
            .schedule(
                "0 * * * *",
                TestTask {
                    name: "new-at-boot".into(),
                },
            )
            .await
            .unwrap();
        let after_hour =
            minute + jiff::SignedDuration::from_mins(60) + jiff::SignedDuration::from_secs(12);
        let runs = scheduler.run_due_at(after_hour).await.unwrap();
        assert_eq!(runs.len(), 3);
        assert!(runs.iter().any(|run| run.name == "new-at-boot"));
    }

    #[tokio::test(start_paused = true)]
    async fn continuous_runner_starts_a_due_minute_job_even_at_second_twenty() {
        let scheduler = Scheduler::new();
        let starts = Arc::new(AtomicUsize::new(0));
        scheduler
            .schedule(
                "0 * * * *",
                CountTask {
                    starts: Arc::clone(&starts),
                    duration: Duration::ZERO,
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        let clock = simulated_clock();
        scheduler
            .run_until(sleep(Duration::from_secs(1)), || {
                clock() + jiff::SignedDuration::from_secs(20)
            })
            .await
            .unwrap();
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    struct FailsOnce(Arc<AtomicUsize>);

    #[async_trait]
    impl Task for FailsOnce {
        async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(std::io::Error::other("synthetic job failure").into());
            }
            Ok(())
        }

        fn name(&self) -> &str {
            "conditional"
        }
    }

    #[tokio::test]
    async fn conditions_and_failures_consume_only_the_current_occurrence() {
        let scheduler = Scheduler::new();
        let checks = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let minute = Timestamp::new(1_704_067_200, 0).unwrap();
        let count = Arc::clone(&checks);
        scheduler
            .schedule_builder()
            .every_seconds(5)
            .when(|| true)
            .skip(move || count.fetch_add(1, Ordering::SeqCst) == 0)
            .schedule(&scheduler, FailsOnce(Arc::clone(&attempts)))
            .await
            .unwrap();
        assert_eq!(checks.load(Ordering::SeqCst), 0);

        let off_slot = minute + jiff::SignedDuration::from_secs(4);
        assert!(scheduler.run_due_at(off_slot).await.unwrap().is_empty());
        for second in [5, 10, 15] {
            let slot = minute + jiff::SignedDuration::from_secs(second);
            let reports = scheduler.run_due_at(slot).await.unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(reports[0].scheduled_for, slot);
            match second {
                5 => assert!(matches!(
                    reports[0].outcome,
                    TaskRunOutcome::Skipped(TaskSkipReason::Condition)
                )),
                10 => assert!(matches!(&reports[0].outcome,
                    TaskRunOutcome::Failed(SchedulerError::TaskFailed(message))
                        if message == "synthetic job failure"
                )),
                _ => assert!(matches!(reports[0].outcome, TaskRunOutcome::Completed)),
            }
            assert!(scheduler.run_due_at(slot).await.unwrap().is_empty());
        }
        assert_eq!(checks.load(Ordering::SeqCst), 3);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_panicking_condition_does_not_stop_other_jobs_or_later_runs() {
        let scheduler = Scheduler::new();
        let checks = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&checks);
        let slot = Timestamp::new(1_704_067_201, 0).unwrap();
        scheduler
            .schedule_builder()
            .every_second()
            .when(move || {
                assert!(
                    count.fetch_add(1, Ordering::SeqCst) > 0,
                    "synthetic condition panic"
                );
                true
            })
            .schedule(
                &scheduler,
                TestTask {
                    name: "panics-once".into(),
                },
            )
            .await
            .unwrap();
        scheduler
            .schedule(
                "* * * * * *",
                TestTask {
                    name: "always-ready".into(),
                },
            )
            .await
            .unwrap();

        let reports = scheduler.run_due_at(slot).await.unwrap();
        assert!(reports.iter().any(|run| {
            run.name == "panics-once"
                && matches!(&run.outcome,
                TaskRunOutcome::Failed(SchedulerError::TaskFailed(message))
                    if message == "Scheduled task condition panicked")
        }));
        assert!(reports.iter().any(|run| {
            run.name == "always-ready" && matches!(run.outcome, TaskRunOutcome::Completed)
        }));
        let reports = scheduler
            .run_due_at(slot + jiff::SignedDuration::from_secs(1))
            .await
            .unwrap();
        assert_eq!(reports.len(), 2);
        assert!(reports
            .iter()
            .all(|run| matches!(run.outcome, TaskRunOutcome::Completed)));
    }

    #[tokio::test]
    async fn narrow_time_window_does_not_expand_daily_cadence() {
        let scheduler = Scheduler::new();
        let day = Timestamp::new(1_704_067_200, 0).unwrap();
        scheduler
            .schedule_builder()
            .daily()
            .at("23:30")
            .between("22:45", "01:15")
            .schedule(
                &scheduler,
                TestTask {
                    name: "nightly".into(),
                },
            )
            .await
            .unwrap();
        assert!(scheduler
            .run_due_at(
                day + jiff::SignedDuration::from_hours(22) + jiff::SignedDuration::from_mins(45)
            )
            .await
            .unwrap()
            .is_empty());
        let reports = scheduler
            .run_due_at(
                day + jiff::SignedDuration::from_hours(23) + jiff::SignedDuration::from_mins(30),
            )
            .await
            .unwrap();
        assert_eq!(reports.len(), 1);
        assert!(matches!(reports[0].outcome, TaskRunOutcome::Completed));
    }

    #[tokio::test]
    async fn scheduler_does_not_register_one_server_without_redis() {
        let scheduler = Scheduler::new();
        let result = scheduler
            .schedule_builder()
            .on_one_server()
            .schedule(
                &scheduler,
                TestTask {
                    name: "exclusive".into(),
                },
            )
            .await;
        assert!(matches!(result, Err(SchedulerError::TaskFailed(_))));
        assert_eq!(scheduler.task_count().await, 0);
    }

    #[test]
    fn five_field_cron_uses_unix_weekdays() {
        let sunday = Timestamp::new(1_703_980_800, 0).unwrap();
        let monday = sunday + jiff::SignedDuration::from_hours(24);
        let nine = jiff::SignedDuration::from_hours(9);

        assert_eq!(
            parse_cron("0 9 * * 1")
                .unwrap()
                .after(sunday.to_zoned(TimeZone::UTC))
                .next()
                .map(|slot| slot.timestamp()),
            Some(monday + nine)
        );
        for day in [0, 7] {
            assert_eq!(
                parse_cron(&format!("0 9 * * {day}"))
                    .unwrap()
                    .after(sunday.to_zoned(TimeZone::UTC))
                    .next()
                    .map(|slot| slot.timestamp()),
                Some(sunday + nine),
            );
        }
        assert!(parse_cron("0 9 * * 1-5/0").is_err());
        assert!(parse_cron("0 9 * * 8").is_err());
    }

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
    async fn tasks_preserve_cron_expression_and_timezone() {
        let scheduler = Scheduler::new();
        scheduler
            .schedule_in(
                "15 10 * * 1-5",
                TimeZone::get("Europe/Zurich").unwrap(),
                TestTask {
                    name: "weekday".into(),
                },
            )
            .await
            .unwrap();
        let tasks = scheduler.tasks().await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "weekday");
        assert_eq!(tasks[0].expression, "15 10 * * 1-5");
        assert_eq!(tasks[0].timezone, "Europe/Zurich");
        scheduler
            .schedule_in(
                "0 11 * * *",
                TimeZone::fixed(jiff::tz::offset(-10)),
                TestTask {
                    name: "fixed".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(scheduler.tasks().await[1].timezone, "-10");
        scheduler
            .schedule_in(
                "0 11 * * *",
                TimeZone::posix("EST5EDT,M3.2.0,M11.1.0").unwrap(),
                TestTask {
                    name: "custom".into(),
                },
            )
            .await
            .unwrap();
        assert_eq!(scheduler.tasks().await[2].timezone, "Custom");
    }

    #[tokio::test]
    async fn future_schedule_skips_missing_times_and_lists_both_repeated_times() {
        let scheduler = Scheduler::new();
        scheduler
            .schedule_in(
                "30 2 * * *",
                TimeZone::get("Europe/Zurich").unwrap(),
                TestTask { name: "dst".into() },
            )
            .await
            .unwrap();

        for (after, next) in [
            ("2026-03-29T00:00:00Z", "2026-03-30T02:30:00+02:00"),
            ("2026-10-25T00:00:00Z", "2026-10-25T02:30:00+02:00"),
            ("2026-10-25T00:30:00Z", "2026-10-25T02:30:00+01:00"),
            ("2026-10-25T01:30:00Z", "2026-10-26T02:30:00+01:00"),
        ] {
            let tasks = scheduler.tasks_at(after.parse().unwrap()).await;
            assert_eq!(rfc3339(tasks[0].next_run.as_ref().unwrap()), next);
        }
    }

    #[tokio::test]
    async fn future_schedule_handles_transition_boundary_and_exhausted_year() {
        let scheduler = Scheduler::new();
        scheduler
            .schedule_in(
                "0 0 3 29 3 * 2026",
                TimeZone::get("Europe/Zurich").unwrap(),
                TestTask {
                    name: "boundary".into(),
                },
            )
            .await
            .unwrap();
        scheduler
            .schedule(
                "*/10 * * * * *",
                TestTask {
                    name: "seconds".into(),
                },
            )
            .await
            .unwrap();
        let tasks = scheduler
            .tasks_at("2026-03-29T00:59:59Z".parse().unwrap())
            .await;
        assert_eq!(
            rfc3339(tasks[0].next_run.as_ref().unwrap()),
            "2026-03-29T03:00:00+02:00"
        );
        assert_eq!(
            rfc3339(tasks[1].next_run.as_ref().unwrap()),
            "2026-03-29T01:00:00+00:00"
        );
        let tasks = scheduler
            .tasks_at("2026-03-29T01:00:00Z".parse().unwrap())
            .await;
        assert!(tasks[0].next_run.is_none());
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

    #[tokio::test]
    async fn late_poll_runs_the_most_recent_seconds_slot_once() {
        let scheduler = Scheduler::new();
        scheduler
            .schedule(
                "*/5 * * * * *",
                CountTask {
                    starts: Arc::new(AtomicUsize::new(0)),
                    duration: Duration::ZERO,
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        let start = "2026-01-01T00:00:04Z".parse::<Timestamp>().unwrap();
        assert!(scheduler.run_due_at(start).await.unwrap().is_empty());
        let late = start + jiff::SignedDuration::from_secs(8);
        let outcomes = scheduler.run_due_at(late).await.unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            outcomes[0].scheduled_for,
            start + jiff::SignedDuration::from_secs(6)
        );
        assert!(scheduler.run_due_at(late).await.unwrap().is_empty());
        assert!(scheduler.run_due_at(start).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn fluent_weekdays_use_the_named_utc_days() {
        let scheduler = Scheduler::new();
        scheduler
            .schedule_builder()
            .at("09:00")
            .weekdays()
            .schedule(
                &scheduler,
                CountTask {
                    starts: Arc::new(AtomicUsize::new(0)),
                    duration: Duration::ZERO,
                    panic_first: false,
                },
            )
            .await
            .unwrap();
        let sunday = "2026-01-04T09:00:00Z".parse::<Timestamp>().unwrap();
        assert!(scheduler.run_due_at(sunday).await.unwrap().is_empty());
        let monday = sunday + jiff::SignedDuration::from_hours(24);
        assert_eq!(scheduler.run_due_at(monday).await.unwrap().len(), 1);
    }

    #[test]
    fn same_name_run_claims_track_each_concurrent_run() {
        let tasks = Running::default();
        let first = RunningGuard::acquire(&tasks, "observed", false).unwrap();
        let second = RunningGuard::acquire(&tasks, "observed", false).unwrap();
        drop(first);
        assert!(RunningGuard::acquire(&tasks, "observed", true).is_none());
        drop(second);
        assert!(RunningGuard::acquire(&tasks, "observed", true).is_some());
    }
}

#[cfg(all(test, feature = "redis-locks"))]
mod redis_tests;
