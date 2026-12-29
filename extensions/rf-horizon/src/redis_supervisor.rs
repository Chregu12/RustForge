//! Run actual RustForge queue workers under a process-local supervisor.

use crate::{
    runtime_history::{AttemptOutcome, JobAttempt, RuntimeHistory, SnapshotKind},
    BalanceStrategy, CurrentJob, JobMetricsSnapshot, JobTypeMetrics, MetricSnapshot, QueueMetrics,
    Supervisor, WorkerProcess, WorkerProcessStatus, WorkerRegistry,
};
use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use futures::FutureExt;
use jiff::Timestamp;
use rf_queue::{JobMetadata, JobOutcome, JobReservation, Queue, QueueResult, RedisQueue, Worker};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{watch, Notify},
    task::{AbortHandle, Id, JoinSet},
    time::timeout,
};

/// Runtime bounds for a Redis supervisor.
#[derive(Debug, Clone)]
pub struct RedisSupervisorOptions {
    /// Minimum Redis reservation lease. The backend also covers each job's timeout.
    pub reservation_timeout: Duration,
    /// Time to wait for in-flight jobs and acknowledgements before aborting workers.
    pub shutdown_timeout: Duration,
    /// Additional idle wait between backend polls.
    pub poll_interval: Duration,
}

impl Default for RedisSupervisorOptions {
    fn default() -> Self {
        Self {
            reservation_timeout: Duration::from_secs(90),
            shutdown_timeout: Duration::from_secs(75),
            poll_interval: Duration::from_millis(200),
        }
    }
}

/// Managed queue allocation and worker recycling limits.
#[derive(Debug, Clone, Default)]
pub struct WorkerPoolPolicy {
    /// Ordered queue names. Empty uses the supervisor's configured queue.
    pub queues: Vec<String>,
    /// Use observed mean runtime times backlog for auto allocation.
    pub scale_by_runtime: bool,
    /// Allow this pool to continue reserving jobs during maintenance.
    pub force_during_maintenance: bool,
    /// Recycle a worker after this many acknowledged attempts.
    pub max_jobs: Option<u64>,
    /// Recycle a worker on the first safe boundary after this duration.
    pub max_runtime: Option<Duration>,
}

/// Real worker lifecycle observable by local operators and the status API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisSupervisorPhase {
    #[default]
    Stopped,
    Running,
    Paused,
    Draining,
    Failed,
    TimedOut,
    Aborted,
}

/// Point-in-time snapshot of one managed Redis worker pool.
#[derive(Debug, Clone, Serialize)]
pub struct RedisSupervisorSnapshot {
    pub name: String,
    pub queue: String,
    pub phase: RedisSupervisorPhase,
    pub started_at: Option<Timestamp>,
    pub workers: Vec<WorkerProcess>,
    pub min_processes: u32,
    pub max_processes: u32,
    pub max_attempts: u32,
    pub timeout_seconds: u32,
    pub history_error: bool,
    pub maintenance: bool,
    pub scaling_error: bool,
    pub queues: Vec<String>,
}

/// An oldest-ready queue age observation above its notification threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueWaitAlert {
    pub queue: String,
    pub oldest_created_at: Timestamp,
    pub wait_ms: u64,
    pub threshold_ms: u64,
    pub observed_at: Timestamp,
}

#[derive(Default)]
struct RuntimeState {
    phase: RedisSupervisorPhase,
    started_at: Option<Timestamp>,
    stop: Option<watch::Sender<bool>>,
    paused: Arc<AtomicBool>,
    registry: Option<WorkerRegistry>,
}

/// Owns the lifecycle and telemetry of a configurable pool of queue worker tasks.
///
/// Use [`Self::run_until`] from an application-owned Tokio task. A clone
/// can request a drain without exposing a remote process-control endpoint.
#[derive(Clone)]
pub struct RedisSupervisor {
    config: Arc<Supervisor>,
    options: RedisSupervisorOptions,
    queue: Arc<RedisQueue>,
    state: Arc<Mutex<RuntimeState>>,
    history: RuntimeHistory,
    history_error: Arc<AtomicBool>,
    reservations: Arc<tokio::sync::RwLock<()>>,
    pause_commands: Arc<tokio::sync::Mutex<()>>,
    maintenance: Arc<AtomicBool>,
    scaling_error: Arc<AtomicBool>,
    rebalance: Arc<Notify>,
    policy: Arc<WorkerPoolPolicy>,
}

impl RedisSupervisor {
    /// Connect to the Redis queue and enable receipt-based reservation recovery.
    ///
    /// Starts the configured minimum for a single queue. Use
    /// [`Self::with_pool_policy`] to configure a multi-queue pool.
    pub async fn connect(
        config: Supervisor,
        redis_url: &str,
        prefix: &str,
        options: RedisSupervisorOptions,
    ) -> Result<Self> {
        if config.name.trim().is_empty()
            || config.queue.trim().is_empty()
            || prefix.trim().is_empty()
        {
            bail!("Supervisor name, queue and Redis prefix are required");
        }
        if config.min_processes == 0
            || (config.max_processes != 0 && config.min_processes > config.max_processes)
            || config.max_processes > 256
        {
            bail!("Supervisor worker count must be between one and its maximum");
        }
        if config.timeout == 0 || config.tries == 0 {
            bail!("Supervisor timeout and attempt limit must be positive");
        }
        if options.shutdown_timeout.is_zero() || options.poll_interval.is_zero() {
            bail!("Supervisor shutdown timeout and poll interval must be positive");
        }

        let queue = RedisQueue::new(redis_url, prefix)
            .await?
            .with_reservation_timeout(options.reservation_timeout)?;
        let history = RuntimeHistory::connect(redis_url, prefix, &config.name).await?;
        Ok(Self {
            config: Arc::new(config),
            options,
            queue: Arc::new(queue),
            state: Arc::new(Mutex::new(RuntimeState::default())),
            history,
            history_error: Arc::default(),
            reservations: Arc::default(),
            pause_commands: Arc::default(),
            maintenance: Arc::default(),
            scaling_error: Arc::default(),
            rebalance: Arc::default(),
            policy: Arc::default(),
        })
    }

    /// Configure a pool before cloning it or starting its workers.
    pub fn with_pool_policy(mut self, policy: WorkerPoolPolicy) -> Result<Self> {
        if Arc::get_mut(&mut self.state).is_none() {
            bail!("configure the Redis worker pool before sharing its supervisor");
        }
        let count = policy.queues.len().max(1) as u32;
        let mut names = HashSet::new();
        if policy.queues.len() > 64
            || policy
                .queues
                .iter()
                .any(|queue| queue.trim().is_empty() || !names.insert(queue))
            || policy.max_jobs == Some(0)
            || policy.max_runtime.is_some_and(|value| value.is_zero())
            || (self.config.max_processes != 0
                && self.config.balance != BalanceStrategy::Fixed
                && count.saturating_mul(self.config.min_processes) > self.config.max_processes)
        {
            bail!("invalid Redis supervisor queue allocation or recycling limits");
        }
        self.policy = Arc::new(policy);
        Ok(self)
    }

    fn queue_names(&self) -> &[String] {
        if self.policy.queues.is_empty() {
            std::slice::from_ref(&self.config.queue)
        } else {
            &self.policy.queues
        }
    }

    /// Enter or leave maintenance without changing the operator pause state.
    pub async fn set_maintenance(&self, enabled: bool) {
        let _command = self.pause_commands.lock().await;
        self.maintenance.store(enabled, Ordering::Release);
        if enabled && !self.policy.force_during_maintenance {
            drop(self.reservations.write().await);
        } else {
            self.rebalance.notify_one();
        }
    }

    pub fn request_rebalance(&self) -> bool {
        if self.config.balance != BalanceStrategy::Auto
            || self.config.max_processes == 0
            || self.state.lock().unwrap().stop.is_none()
        {
            return false;
        }
        self.rebalance.notify_one();
        true
    }

    /// The configured supervisor name.
    pub fn name(&self) -> &str {
        &self.config.name
    }

    pub(crate) fn phase(&self) -> RedisSupervisorPhase {
        self.state.lock().unwrap().phase
    }

    /// Show live workers and acknowledged outcomes for the current or last run.
    pub async fn status(&self) -> RedisSupervisorSnapshot {
        let (phase, started_at, registry) = {
            let state = self.state.lock().unwrap();
            (state.phase, state.started_at, state.registry.clone())
        };
        let mut workers = match registry {
            Some(registry) => registry.all().await,
            None => Vec::new(),
        };
        if !matches!(
            phase,
            RedisSupervisorPhase::Running
                | RedisSupervisorPhase::Paused
                | RedisSupervisorPhase::Draining
        ) {
            for worker in &mut workers {
                worker.stop();
            }
        }
        workers.sort_by(|left, right| left.id.cmp(&right.id));
        RedisSupervisorSnapshot {
            name: self.config.name.clone(),
            queue: self.config.queue.clone(),
            phase,
            started_at,
            workers,
            min_processes: self.config.min_processes,
            max_processes: self.config.max_processes,
            max_attempts: self.config.tries,
            timeout_seconds: self.config.timeout,
            history_error: self.history_error.load(Ordering::Acquire),
            maintenance: self.maintenance.load(Ordering::Acquire),
            scaling_error: self.scaling_error.load(Ordering::Acquire),
            queues: self.queue_names().to_vec(),
        }
    }

    pub async fn history(&self) -> Result<Vec<JobAttempt>> {
        self.history.list().await
    }

    /// Poll a configured queue for an oldest-ready notification. Call this from
    /// the application's monitor and route returned alerts to its receiver.
    ///
    /// The default threshold is 60 seconds. An explicit zero disables a queue.
    /// Redis atomically suppresses duplicate alerts across supervisor replicas for
    /// the cooldown. Notification delivery and retries belong to the receiver.
    pub async fn poll_wait_alert(
        &self,
        queue: &str,
        threshold: Option<Duration>,
        cooldown: Duration,
    ) -> Result<Option<QueueWaitAlert>> {
        anyhow::ensure!(
            self.queue_names().iter().any(|name| name == queue),
            "Queue is outside this supervisor"
        );
        let threshold = threshold.unwrap_or(Duration::from_secs(60));
        if threshold.is_zero() {
            return Ok(None);
        }
        let threshold_ms = u64::try_from(threshold.as_millis())?;
        anyhow::ensure!(
            threshold_ms > 0,
            "Wait threshold must be at least one millisecond"
        );
        let cooldown_ms = u64::try_from(cooldown.as_millis())?;
        anyhow::ensure!(
            (1..=86_400_000).contains(&cooldown_ms),
            "Wait alert cooldown must be between 1 millisecond and 24 hours"
        );
        let Some(oldest_created_at) = self
            .queue
            .creation_time_of_oldest_pending_job(queue)
            .await?
        else {
            return Ok(None);
        };
        let oldest_created_at =
            Timestamp::from_nanosecond(oldest_created_at.unix_timestamp_nanos())?;
        let observed_at = Timestamp::now();
        let wait_ms =
            u64::try_from(observed_at.duration_since(oldest_created_at).as_millis()).unwrap_or(0);
        if wait_ms < threshold_ms || !self.history.claim_wait_alert(queue, cooldown_ms).await? {
            return Ok(None);
        }
        Ok(Some(QueueWaitAlert {
            queue: queue.to_owned(),
            oldest_created_at,
            wait_ms,
            threshold_ms,
            observed_at,
        }))
    }

    /// Read each configured queue's Redis backlog and retained attempts, together
    /// with the jobs currently executing in this supervisor's worker pool.
    pub async fn queue_metrics(&self) -> Result<HashMap<String, QueueMetrics>> {
        let attempts = self.history().await?;
        let status = self.status().await;
        let minute_ago = Timestamp::now() - jiff::SignedDuration::from_mins(1);
        let mut result = HashMap::new();

        for queue in self.queue_names() {
            let mut metrics = QueueMetrics::new(queue);
            metrics.jobs_pending = self.queue.size(queue).await? as u64;
            metrics.jobs_processing = status
                .workers
                .iter()
                .filter(|worker| {
                    worker
                        .current_job
                        .as_ref()
                        .is_some_and(|job| job.queue.as_deref().unwrap_or(&worker.queue) == queue)
                })
                .count() as u64;

            let mut wait_sum = 0.0;
            let mut wait_count = 0;
            for attempt in attempts.iter().filter(|attempt| &attempt.queue == queue) {
                match attempt.outcome {
                    AttemptOutcome::Completed => {
                        metrics.record_success(attempt.duration_ms as f64);
                        if attempt.recorded_at >= minute_ago {
                            metrics.throughput_per_minute += 1.0;
                        }
                    }
                    AttemptOutcome::Failed => metrics.record_failure(),
                    AttemptOutcome::Retrying => {}
                }
                if let Some(wait_ms) = attempt.wait_ms {
                    wait_sum += wait_ms as f64;
                    wait_count += 1;
                }
            }
            if wait_count > 0 {
                metrics.average_wait_time_ms = wait_sum / f64::from(wait_count);
            }
            result.insert(queue.clone(), metrics);
        }
        Ok(result)
    }

    /// Sample queue metrics and keep at most the configured number of snapshots in Redis.
    /// Schedule calls in the application at the desired interval.
    pub async fn capture_queue_snapshot(&self, retain: NonZeroUsize) -> Result<MetricSnapshot> {
        let snapshot = MetricSnapshot::from_metrics(&self.queue_metrics().await?);
        self.history
            .append_snapshot(SnapshotKind::Queue, &snapshot, retain)
            .await?;
        Ok(snapshot)
    }

    /// Read durable queue snapshots in reverse publication order.
    pub async fn queue_snapshots(&self, limit: NonZeroUsize) -> Result<Vec<MetricSnapshot>> {
        self.history
            .list_snapshots(SnapshotKind::Queue, limit)
            .await
    }

    /// Clear the supervisor's durable queue snapshots while retaining job attempt history.
    pub async fn clear_queue_snapshots(&self) -> Result<()> {
        self.history.clear_snapshots(SnapshotKind::Queue).await
    }

    /// Read current in-flight work and retained acknowledgement metrics by job type.
    pub async fn job_metrics(&self) -> Result<JobMetricsSnapshot> {
        let attempts = self.history().await?;
        let status = self.status().await;
        let timestamp = Timestamp::now();
        let minute_ago = timestamp - jiff::SignedDuration::from_mins(1);
        let mut jobs = BTreeMap::<String, JobTypeMetrics>::new();
        for worker in status.workers {
            if let Some(job) = worker.current_job {
                jobs.entry(job.name).or_default().processing += 1;
            }
        }
        for attempt in attempts {
            let metrics = jobs.entry(attempt.job_type).or_default();
            match attempt.outcome {
                AttemptOutcome::Completed => {
                    metrics.completed += 1;
                    metrics.completions_per_minute += u64::from(attempt.recorded_at >= minute_ago);
                }
                AttemptOutcome::Retrying => metrics.retrying += 1,
                AttemptOutcome::Failed => metrics.failed += 1,
            }
            let count = (metrics.completed + metrics.retrying + metrics.failed) as f64;
            metrics.average_attempt_duration_ms +=
                (attempt.duration_ms as f64 - metrics.average_attempt_duration_ms) / count;
        }
        Ok(JobMetricsSnapshot { timestamp, jobs })
    }

    /// Sample job-type metrics with their own count-based Redis retention.
    pub async fn capture_job_snapshot(&self, retain: NonZeroUsize) -> Result<JobMetricsSnapshot> {
        let snapshot = self.job_metrics().await?;
        self.history
            .append_snapshot(SnapshotKind::Job, &snapshot, retain)
            .await?;
        Ok(snapshot)
    }

    /// Read durable job-type snapshots in reverse publication order.
    pub async fn job_snapshots(&self, limit: NonZeroUsize) -> Result<Vec<JobMetricsSnapshot>> {
        self.history.list_snapshots(SnapshotKind::Job, limit).await
    }

    /// Clear durable job-type snapshots while retaining job attempt history.
    pub async fn clear_job_snapshots(&self) -> Result<()> {
        self.history.clear_snapshots(SnapshotKind::Job).await
    }

    /// Pause reservations or resume them. Work already being reserved or
    /// executed continues and is acknowledged normally.
    pub async fn set_paused(&self, paused: bool) -> bool {
        let _command = self.pause_commands.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if !matches!(
                state.phase,
                RedisSupervisorPhase::Running | RedisSupervisorPhase::Paused
            ) || state.stop.as_ref().is_none_or(|stop| *stop.borrow())
            {
                return false;
            }
            state.paused.store(paused, Ordering::Release);
            state.phase = if paused {
                RedisSupervisorPhase::Paused
            } else {
                RedisSupervisorPhase::Running
            };
        }
        if paused {
            // Redis already polling the ready list may reserve a job. Wait for
            // every in-progress reservation before acknowledging the command.
            drop(self.reservations.write().await);
        } else {
            self.rebalance.notify_one();
        }
        true
    }

    /// Stop taking new work and let existing handlers and acknowledgements drain.
    /// Returns whether a run was active.
    pub fn request_stop(&self) -> bool {
        let state = self.state.lock().unwrap();
        if let Some(stop) = &state.stop {
            stop.send_replace(true);
            true
        } else {
            false
        }
    }

    /// Run until shutdown is requested, the supplied signal resolves, or a worker fails.
    ///
    /// Register handlers by configuring each supplied worker. The supervisor
    /// owns these tasks and aborts the remainder when the drain deadline expires.
    /// A later call starts a new pool. Dropping the run aborts it, allowing the
    /// Redis leases to recover abandoned work.
    pub async fn run_until<F, S>(&self, configure: F, shutdown: S) -> Result<()>
    where
        F: Fn(Worker) -> Worker + Send + Sync,
        S: Future<Output = ()> + Send,
    {
        let (stop, mut stopping) = watch::channel(false);
        let (registry, paused) = {
            let mut state = self.state.lock().unwrap();
            if state.stop.is_some() {
                bail!("Redis supervisor already has an active run");
            }
            let registry = WorkerRegistry::new();
            state.phase = RedisSupervisorPhase::Running;
            state.started_at = Some(Timestamp::now());
            state.stop = Some(stop.clone());
            state.registry = Some(registry.clone());
            state.paused = Arc::new(AtomicBool::new(false));
            (registry, state.paused.clone())
        };
        let mut guard = RunGuard {
            state: &self.state,
            final_phase: RedisSupervisorPhase::Aborted,
        };
        let mut workers = JoinSet::<QueueResult<()>>::new();
        let mut shutdown = std::pin::pin!(shutdown.fuse());
        let mut slots = HashMap::<Id, Slot>::new();
        let mut sequence = 0;
        let names = self.queue_names();
        let mut target = self.minimum_allocation();
        let timer_interval = Duration::from_secs(u64::from(self.config.balance_cooldown.max(1)));
        let mut timer =
            tokio::time::interval_at(tokio::time::Instant::now() + timer_interval, timer_interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_balance: Option<tokio::time::Instant> = None;
        let first_error = loop {
            let retirement = slots
                .values()
                .filter_map(|slot| slot.retired_at)
                .map(|retired| {
                    tokio::time::Instant::from_std(retired + self.options.shutdown_timeout)
                })
                .min();
            tokio::select! {
                biased;
                () = &mut shutdown => break None,
                () = async { drop(stopping.wait_for(|requested| *requested).await); } => break None,
                result = workers.join_next_with_id(), if !workers.is_empty() => {
                    match result {
                        Some(Ok((id, result))) => {
                            if let Some(slot) = slots.remove(&id) {
                                registry.unregister(&slot.worker_id).await;
                            }
                            if let Err(error) = result { break Some(anyhow!(error)); }
                        }
                        Some(Err(error)) => {
                            let slot = slots.remove(&error.id());
                            if let Some(slot) = &slot { registry.unregister(&slot.worker_id).await; }
                            if !slot.is_some_and(|slot| slot.retiring && error.is_cancelled()) {
                                break Some(anyhow!(error));
                            }
                        }
                        None => {}
                    }
                },
                () = async {
                    if let Some(deadline) = retirement { tokio::time::sleep_until(deadline).await; }
                }, if retirement.is_some() => {
                    for slot in slots.values_mut() {
                        if slot.retired_at.is_some_and(|time| time.elapsed() >= self.options.shutdown_timeout) {
                            slot.abort.abort();
                            slot.retired_at = None;
                        }
                    }
                },
                () = async {
                    tokio::select! {
                        _ = timer.tick() => {},
                        _ = self.rebalance.notified() => {},
                    }
                } => {
                    if self.config.balance == BalanceStrategy::Auto && !self.blocked(&paused)
                        && last_balance.is_none_or(|time| time.elapsed() >= timer_interval)
                    {
                        match timeout(Duration::from_secs(2), self.desired_allocation()).await {
                            Ok(Ok(desired)) => {
                                shift_target(&mut target, &desired, self.config.balance_max_shift.max(1), self.config.max_processes);
                                self.scaling_error.store(false, Ordering::Release);
                            }
                            _ => self.scaling_error.store(true, Ordering::Release),
                        }
                        last_balance = Some(tokio::time::Instant::now());
                    }
                },
                () = std::future::ready(()), if slots.is_empty() && target.iter().sum::<u32>() > 0 && !self.blocked(&paused) => {}
            }
            if self.blocked(&paused) {
                continue;
            }
            let mut allocation = vec![0u32; target.len()];
            for slot in slots.values().filter(|slot| !slot.retiring) {
                allocation[slot.queue] += 1;
            }
            for (queue, desired) in target.iter().copied().enumerate() {
                let excess = allocation[queue].saturating_sub(desired);
                for slot in slots
                    .values_mut()
                    .filter(|slot| !slot.retiring && slot.queue == queue)
                    .take(excess as usize)
                {
                    slot.stop.send_replace(true);
                    slot.retiring = true;
                    slot.retired_at = Some(Instant::now());
                }
            }
            for (queue, desired) in target.iter().copied().enumerate() {
                let deficit = desired
                    .saturating_sub(allocation[queue])
                    .min(self.config.max_processes.saturating_sub(slots.len() as u32));
                for _ in 0..deficit {
                    sequence += 1;
                    // Fixed balancing preserves configured priority within each worker.
                    let queues = if self.config.balance == BalanceStrategy::Fixed {
                        names.to_vec()
                    } else {
                        vec![names[queue].clone()]
                    };
                    let slot = self
                        .spawn_worker(
                            &mut workers,
                            &registry,
                            &configure,
                            &paused,
                            queue,
                            queues,
                            sequence,
                        )
                        .await;
                    slots.insert(slot.abort.id(), slot);
                }
            }
        };
        self.state.lock().unwrap().phase = RedisSupervisorPhase::Draining;
        stop.send_replace(true);

        let drain = timeout(self.options.shutdown_timeout, async {
            let mut result = first_error.map_or(Ok(()), Err);
            while let Some(joined) = workers.join_next_with_id().await {
                let outcome = match joined {
                    Ok((_, worker)) => worker.map_err(anyhow::Error::from),
                    Err(error)
                        if error.is_cancelled()
                            && slots.get(&error.id()).is_some_and(|slot| slot.retiring) =>
                    {
                        Ok(())
                    }
                    Err(error) => Err(anyhow!(error)),
                };
                result = result.and(outcome);
            }
            result
        })
        .await;

        let result = match drain {
            Ok(Ok(())) => {
                guard.final_phase = RedisSupervisorPhase::Stopped;
                Ok(())
            }
            Ok(Err(error)) => {
                guard.final_phase = RedisSupervisorPhase::Failed;
                Err(error)
            }
            Err(_) => {
                workers.abort_all();
                while workers.join_next().await.is_some() {}
                guard.final_phase = RedisSupervisorPhase::TimedOut;
                Err(anyhow!("Redis supervisor exceeded its shutdown deadline"))
            }
        };
        registry.stop_all().await;
        result
    }
    fn blocked(&self, paused: &AtomicBool) -> bool {
        paused.load(Ordering::Acquire)
            || self.maintenance.load(Ordering::Acquire) && !self.policy.force_during_maintenance
    }

    fn minimum_allocation(&self) -> Vec<u32> {
        let count = if self.config.balance == BalanceStrategy::Fixed {
            1
        } else {
            self.queue_names().len()
        };
        if self.config.balance == BalanceStrategy::Simple && !self.policy.queues.is_empty() {
            let count = count as u32;
            let processes = self.config.max_processes / count;
            let remainder = self.config.max_processes % count;
            return (0..count)
                .map(|index| processes + u32::from(index < remainder))
                .collect();
        }
        vec![self.config.min_processes.min(self.config.max_processes); count]
    }

    async fn desired_allocation(&self) -> Result<Vec<u32>> {
        let mut target = self.minimum_allocation();
        if self.config.balance != BalanceStrategy::Auto {
            return Ok(target);
        }
        let queues = self.queue_names();
        let mut weights = Vec::new();
        let mut pending = 0usize;
        let history = if self.policy.scale_by_runtime {
            self.history.list().await?
        } else {
            Vec::new()
        };
        for queue in queues {
            let backlog = self.queue.size(queue).await?;
            pending = pending.saturating_add(backlog);
            let mut count = 0;
            let mut duration = 0f64;
            for item in history.iter().filter(|item| &item.queue == queue) {
                count += 1;
                duration += item.duration_ms as f64;
            }
            let startup = if count == 0 {
                1.0
            } else {
                (duration / f64::from(count)).max(1.0)
            };
            weights.push(backlog as f64 * startup);
        }
        if pending == 0 {
            return Ok(target);
        }
        let mut remaining = self
            .config
            .max_processes
            .saturating_sub(target.iter().sum::<u32>())
            .min(pending.min(u32::MAX as usize) as u32);
        while remaining > 0 {
            let Some(index) = (0..weights.len()).max_by(|&left, &right| {
                let score = |index: usize| weights[index] / f64::from(target[index] + 1);
                score(left)
                    .total_cmp(&score(right))
                    .then_with(|| right.cmp(&left))
            }) else {
                break;
            };
            if weights[index] == 0.0 {
                break;
            }
            target[index] += 1;
            remaining -= 1;
        }
        Ok(target)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_worker<F: Fn(Worker) -> Worker>(
        &self,
        tasks: &mut JoinSet<QueueResult<()>>,
        registry: &WorkerRegistry,
        configure: &F,
        paused: &Arc<AtomicBool>,
        queue: usize,
        queues: Vec<String>,
        number: u64,
    ) -> Slot {
        let id = format!("{}-worker-{number}", self.config.name);
        registry
            .register(WorkerProcess::new(
                &id,
                format!("Worker {number}"),
                &self.config.name,
                &queues[0],
            ))
            .await;
        let mut global = self
            .state
            .lock()
            .unwrap()
            .stop
            .as_ref()
            .expect("run owns stop signal")
            .subscribe();
        let (stop, mut stopping) = watch::channel(false);
        let backend = ObservedQueue {
            backend: self.queue.clone(),
            registry: registry.clone(),
            worker_id: id.clone(),
            paused: paused.clone(),
            maintenance: self.maintenance.clone(),
            force: self.policy.force_during_maintenance,
            stopping: global.clone(),
            retiring: stopping.clone(),
            history: self.history.clone(),
            history_error: self.history_error.clone(),
            started: Mutex::new(None),
            reservations: self.reservations.clone(),
        };
        let worker = configure(Worker::new(Arc::new(backend)))
            .queues(queues)
            .concurrency(1)
            .attempt_limit(self.config.tries)
            .timeout_limit(u64::from(self.config.timeout));
        let options = self.options.clone();
        let policy = self.policy.clone();
        let abort = tasks.spawn(async move {
            let start = Instant::now();
            let mut processed = 0u64;
            loop {
                if *stopping.borrow() || *global.borrow() {
                    return Ok(());
                }
                if policy.max_jobs.is_some_and(|limit| processed >= limit)
                    || policy
                        .max_runtime
                        .is_some_and(|limit| start.elapsed() >= limit)
                {
                    return Ok(());
                }
                if worker.work_once().await? {
                    processed += 1;
                    tokio::task::yield_now().await;
                } else {
                    tokio::select! {
                        _ = stopping.changed() => return Ok(()),
                        _ = global.changed() => return Ok(()),
                        () = tokio::time::sleep(options.poll_interval) => {}
                    }
                }
            }
        });
        Slot {
            worker_id: id,
            queue,
            stop,
            retiring: false,
            retired_at: None,
            abort,
        }
    }
}

fn shift_target(target: &mut [u32], wanted: &[u32], shift: u32, maximum: u32) {
    let mut remaining = shift;
    for (current, desired) in target.iter_mut().zip(wanted) {
        let remove = current.saturating_sub(*desired).min(remaining);
        *current -= remove;
        remaining -= remove;
    }
    remaining = remaining.min(maximum.saturating_sub(target.iter().sum()));
    for (current, desired) in target.iter_mut().zip(wanted) {
        let add = desired.saturating_sub(*current).min(remaining);
        *current += add;
        remaining -= add;
    }
}

struct Slot {
    worker_id: String,
    queue: usize,
    stop: watch::Sender<bool>,
    retiring: bool,
    retired_at: Option<Instant>,
    abort: AbortHandle,
}

struct RunGuard<'a> {
    state: &'a Mutex<RuntimeState>,
    final_phase: RedisSupervisorPhase,
}

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.phase = self.final_phase;
        state.stop = None;
    }
}

struct ObservedQueue {
    backend: Arc<RedisQueue>,
    registry: WorkerRegistry,
    worker_id: String,
    paused: Arc<AtomicBool>,
    maintenance: Arc<AtomicBool>,
    force: bool,
    stopping: watch::Receiver<bool>,
    retiring: watch::Receiver<bool>,
    history: RuntimeHistory,
    history_error: Arc<AtomicBool>,
    started: Mutex<Option<(Instant, Option<u64>)>>,
    reservations: Arc<tokio::sync::RwLock<()>>,
}

#[async_trait]
impl Queue for ObservedQueue {
    async fn push(&self, metadata: JobMetadata) -> QueueResult<String> {
        self.backend.push(metadata).await
    }

    async fn reserve(&self, queue: &str) -> QueueResult<Option<JobMetadata>> {
        let _active = self.reservations.read().await;
        if *self.stopping.borrow()
            || *self.retiring.borrow()
            || self.paused.load(Ordering::Acquire)
            || self.maintenance.load(Ordering::Acquire) && !self.force
        {
            return Ok(None);
        }
        self.backend.reserve(queue).await
    }

    async fn reserve_job(&self, queue: &str) -> QueueResult<Option<JobReservation>> {
        let _active = self.reservations.read().await;
        if *self.stopping.borrow()
            || *self.retiring.borrow()
            || self.paused.load(Ordering::Acquire)
            || self.maintenance.load(Ordering::Acquire) && !self.force
        {
            return Ok(None);
        }
        let result = self.backend.reserve_job(queue).await?;
        if let Some(reservation) = &result {
            let metadata = reservation.metadata();
            let available_at = metadata.execute_at.unwrap_or(metadata.created_at);
            let wait_ms = if reservation.attempt_number() == 1 {
                Timestamp::from_nanosecond(available_at.unix_timestamp_nanos())
                    .ok()
                    .map(|at| Timestamp::now().duration_since(at).as_millis().max(0) as u64)
            } else {
                None
            };
            *self.started.lock().unwrap() = Some((Instant::now(), wait_ms));
            let mut job = CurrentJob::new(&metadata.id, &metadata.job_type);
            job.queue = Some(queue.to_owned());
            self.registry.start_job(&self.worker_id, job).await;
        }
        Ok(result)
    }

    async fn finish_job(
        &self,
        reservation: JobReservation,
        outcome: JobOutcome,
    ) -> QueueResult<()> {
        let success = matches!(outcome, JobOutcome::Completed);
        let (duration_ms, wait_ms) =
            self.started
                .lock()
                .unwrap()
                .take()
                .map_or((0, None), |(started, wait_ms)| {
                    let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    (elapsed, wait_ms)
                });
        let attempt = JobAttempt::new(&reservation, &outcome, duration_ms, wait_ms);
        let result = self.backend.finish_job(reservation, outcome).await;
        if result.is_ok() {
            let recorded = timeout(Duration::from_secs(2), self.history.append(attempt)).await;
            self.history_error
                .store(!matches!(recorded, Ok(Ok(()))), Ordering::Release);
            self.registry.complete_job(&self.worker_id, success).await;
        } else {
            self.registry
                .update_status(&self.worker_id, WorkerProcessStatus::Stopped)
                .await;
        }
        result
    }

    async fn complete(&self, job_id: &str) -> QueueResult<()> {
        self.backend.complete(job_id).await
    }

    async fn fail(&self, job_id: &str, error: &str) -> QueueResult<()> {
        self.backend.fail(job_id, error).await
    }

    async fn retry(&self, metadata: JobMetadata) -> QueueResult<()> {
        self.backend.retry(metadata).await
    }

    async fn size(&self, queue: &str) -> QueueResult<usize> {
        self.backend.size(queue).await
    }

    async fn clear(&self, queue: &str) -> QueueResult<()> {
        self.backend.clear(queue).await
    }
}
