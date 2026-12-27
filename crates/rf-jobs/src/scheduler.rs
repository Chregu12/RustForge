//! Enqueue jobs when cron schedules are due.

use crate::error::{QueueError, SchedulerError};
use crate::job::Job;
use crate::queue::{PreparedDispatch, QueueManager};
use chrono::{DateTime, Utc};
use cron::{Schedule, TimeUnitSpec};
use deadpool_redis::redis::{self, Script};
pub use jiff::tz::TimeZone;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{interval, timeout, MissedTickBehavior};

const REDIS_TIMEOUT: Duration = Duration::from_secs(2);
const OCCURRENCE_TTL_SECS: u64 = 120;

static ENQUEUE_ONCE: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        "
        local now = tonumber(redis.call('TIME')[1])
        local slot = tonumber(ARGV[1])
        if slot < now - 60 or slot > now + 3 then
            return redis.error_reply('ERR Scheduled occurrence outside dispatch window')
        end
        if not redis.acl_check_cmd('DEL', KEYS[1]) then
            return redis.error_reply('ERR Scheduler cannot roll back the occurrence marker')
        end
        if not redis.call('SET', KEYS[1], ARGV[4], 'NX', 'EX', ARGV[2]) then
            if redis.call('GET', KEYS[1]) ~= ARGV[4] then
                return 2
            end
            return 0
        end
        local pushed = redis.pcall('RPUSH', KEYS[2], ARGV[3])
        if type(pushed) == 'table' and pushed.err then
            redis.call('DEL', KEYS[1])
            return redis.error_reply('ERR Scheduled job could not be enqueued')
        end
        return 1
        ",
    )
});

type PrepareJob = Box<dyn Fn(&QueueManager) -> Result<PreparedDispatch, QueueError> + Send + Sync>;

struct ScheduledJob {
    schedule: Schedule,
    timezone: TimeZone,
    minute_resolution: bool,
    name: String,
    prepare: PrepareJob,
}

impl ScheduledJob {
    fn due(&self, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let seconds = now.timestamp();
        let beginning = if self.minute_resolution {
            seconds.div_euclid(60) * 60
        } else {
            seconds
        };
        let slot = DateTime::from_timestamp(beginning, 0)?;
        let timestamp = jiff::Timestamp::from_second(beginning).ok()?;
        let offset = chrono::FixedOffset::east_opt(self.timezone.to_offset(timestamp).seconds())?;
        self.schedule
            .includes(slot.with_timezone(&offset))
            .then_some(slot)
    }

    async fn enqueue(
        &self,
        manager: &QueueManager,
        namespace: &str,
        slot: DateTime<Utc>,
    ) -> Result<bool, SchedulerError> {
        let (manager, payload) = (self.prepare)(manager)?.into_parts();
        let outcome = timeout(REDIS_TIMEOUT, async {
            let mut conn = manager.connection().await?;
            let key = occurrence_key(namespace, &self.name, slot);
            let queue = format!("queue:{}", payload.queue);
            let data = serde_json::to_vec(&payload)?;
            let destination = format!("{}:{}:{queue}", payload.job_type.len(), payload.job_type);
            ENQUEUE_ONCE
                .key(key)
                .key(queue)
                .arg(slot.timestamp())
                .arg(OCCURRENCE_TTL_SECS)
                .arg(data)
                .arg(destination)
                .invoke_async::<u8>(&mut conn)
                .await
                .map_err(|error| {
                    QueueError::ConnectionError(redis::RedisError::from((
                        error.kind(),
                        "Could not enqueue scheduled job",
                    )))
                })
        })
        .await
        .map_err(|_| {
            QueueError::ConnectionError(redis::RedisError::from((
                redis::ErrorKind::IoError,
                "Scheduled job enqueue timed out",
            )))
        })?;
        match outcome? {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(invalid_config(
                "Scheduled name points at conflicting job destinations",
            )),
        }
    }
}

fn occurrence_key(namespace: &str, name: &str, slot: DateTime<Utc>) -> String {
    format!(
        "rf-jobs:schedule:v1:{}:{namespace}:{}:{name}:{}",
        namespace.len(),
        name.len(),
        slot.timestamp(),
    )
}

/// Register and dispatch scheduled jobs on Redis 7 or later.
///
/// A schedule registers a factory, which is only called when its cron
/// expression is due. A minute-based job is eligible throughout its matching
/// minute. For schedules with sub-minute occurrences, only the current second
/// is eligible. The scheduler does not replay earlier minutes.
///
/// The namespace, schedule name, and UTC slot identify one enqueue on the
/// selected Redis database. Replicas of one application must use the same
/// settings. Give independent schedules distinct names or namespaces.
/// Factories can run on multiple replicas and should only construct a job.
/// Redis remembers enqueues for two minutes. Conflicting job types or queue
/// destinations for the same identity are rejected. Configure Redis to retain
/// markers through eviction or failover, and keep the clocks synchronized.
/// The scheduler targets one Redis primary per connection and leaves job
/// execution and handler retries to the worker.
///
/// # Example
///
/// ```ignore
/// let manager = QueueManager::new("redis://localhost:6379").await?;
/// let mut scheduler = Scheduler::new(manager);
/// scheduler.set_namespace("billing")?;
/// scheduler.schedule("0 0 * * *", "daily-report", || DailyReportJob)?;
/// scheduler.start().await?;
/// // When shutting down:
/// scheduler.shutdown().await?;
/// ```
pub struct Scheduler {
    queue_manager: Arc<QueueManager>,
    schedules: Vec<Arc<ScheduledJob>>,
    namespace: String,
    runner: Option<Runner>,
}

struct Runner {
    stop: oneshot::Sender<()>,
    handle: JoinHandle<()>,
}

impl Scheduler {
    /// Create a scheduler using the queue manager's normal job routing rules.
    pub fn new(queue_manager: QueueManager) -> Self {
        Self {
            queue_manager: Arc::new(queue_manager),
            schedules: Vec::new(),
            namespace: "default".into(),
            runner: None,
        }
    }

    /// Choose a stable namespace before starting this scheduler.
    pub fn set_namespace(&mut self, namespace: impl Into<String>) -> Result<(), SchedulerError> {
        let namespace = namespace.into();
        validate_name(&namespace)?;
        if self.runner.is_some() {
            return Err(invalid_config(
                "Cannot change the namespace after scheduler start",
            ));
        }
        self.namespace = namespace;
        Ok(())
    }

    /// Register a named schedule before starting the scheduler.
    ///
    /// Names are stable across restarts and unique within this scheduler.
    /// Five-field cron begins with minutes. Six-field cron begins with seconds.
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
        self.schedule_in(TimeZone::UTC, cron_expr, name, job_factory)
    }

    /// Register a named job schedule in an IANA timezone. Distributed
    /// deduplication uses the actual UTC occurrence, including across DST.
    pub fn schedule_in<F, J>(
        &mut self,
        timezone: TimeZone,
        cron_expr: &str,
        name: &str,
        job_factory: F,
    ) -> Result<(), SchedulerError>
    where
        F: Fn() -> J + Send + Sync + 'static,
        J: Job + 'static,
    {
        if self.runner.is_some() {
            return Err(invalid_config("Register schedules before scheduler start"));
        }
        validate_name(name)?;
        if self.schedules.iter().any(|job| job.name == name) {
            return Err(invalid_config("Duplicate scheduled job name"));
        }
        let normalized = if cron_expr.split_whitespace().count() == 5 {
            std::borrow::Cow::Owned(format!("0 {cron_expr}"))
        } else {
            std::borrow::Cow::Borrowed(cron_expr)
        };
        let schedule = Schedule::from_str(&normalized)
            .map_err(|error| SchedulerError::InvalidCron(error.to_string()))?;
        let seconds = schedule.seconds();
        self.schedules.push(Arc::new(ScheduledJob {
            minute_resolution: seconds.count() == 1 && seconds.includes(0),
            schedule,
            timezone,
            name: name.into(),
            prepare: Box::new(move |manager| manager.prepare_dispatch(job_factory(), None, None)),
        }));
        Ok(())
    }

    /// Start evaluating the registered schedules in the background.
    pub async fn start(&mut self) -> Result<(), SchedulerError> {
        if self.runner.is_some() {
            return Err(invalid_config("Scheduler already running"));
        }
        let (stop, stopped) = oneshot::channel();
        let handle = tokio::spawn(Self::run_scheduler(
            self.schedules.clone(),
            Arc::clone(&self.queue_manager),
            self.namespace.clone(),
            stopped,
        ));
        self.runner = Some(Runner { stop, handle });
        Ok(())
    }

    async fn run_scheduler(
        schedules: Vec<Arc<ScheduledJob>>,
        manager: Arc<QueueManager>,
        namespace: String,
        mut stopped: oneshot::Receiver<()>,
    ) {
        let mut ticks = interval(Duration::from_millis(200));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_slot = vec![None; schedules.len()];
        let mut pending = JoinSet::new();

        loop {
            tokio::select! {
                biased;
                _ = &mut stopped => break,
                result = pending.join_next(), if !pending.is_empty() => {
                    report_dispatch_runner(result);
                }
                _ = ticks.tick() => {
                    let now = Utc::now();
                    for (job, last_slot) in schedules.iter().zip(&mut last_slot) {
                        let Some(slot) = job.due(now) else { continue };
                        if last_slot.is_some_and(|last| slot <= last) {
                            continue;
                        }
                        *last_slot = Some(slot);

                        let job = Arc::clone(job);
                        let manager = Arc::clone(&manager);
                        let namespace = namespace.clone();
                        pending.spawn(async move {
                            match job.enqueue(&manager, &namespace, slot).await {
                                Ok(true) => tracing::info!(task = %job.name, %slot, "Scheduled job enqueued"),
                                Ok(false) => tracing::debug!(task = %job.name, %slot, "Scheduled job already enqueued"),
                                Err(SchedulerError::QueueError(QueueError::InvalidConfig(_))) =>
                                    tracing::error!(task = %job.name, %slot, "Scheduled job configuration rejected"),
                                Err(_) => tracing::error!(task = %job.name, %slot, "Scheduled job enqueue failed"),
                            }
                        });
                    }
                }
            }
        }
        while let Some(result) = pending.join_next().await {
            report_dispatch_runner(Some(result));
        }
    }

    /// Stop evaluating schedules and wait for running enqueue operations.
    pub async fn shutdown(self) -> Result<(), SchedulerError> {
        if let Some(Runner { stop, handle }) = self.runner {
            let _ = stop.send(());
            handle
                .await
                .map_err(|_| invalid_config("Scheduled job runner ended unexpectedly"))?;
        }
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), SchedulerError> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(invalid_config("Invalid scheduled job name or namespace"));
    }
    Ok(())
}

fn invalid_config(message: &str) -> SchedulerError {
    QueueError::InvalidConfig(message.into()).into()
}

fn report_dispatch_runner(result: Option<Result<(), tokio::task::JoinError>>) {
    if result.is_some_and(|result| result.is_err()) {
        tracing::error!("Scheduled job dispatch runner ended unexpectedly");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JobContext, JobResult};
    use async_trait::async_trait;
    use serde::{Deserialize, Serialize};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use uuid::Uuid;

    #[derive(Clone, Serialize, Deserialize)]
    struct TestJob(String);

    #[async_trait]
    impl Job for TestJob {
        async fn handle(&self, _: JobContext) -> JobResult {
            Ok(())
        }

        fn queue(&self) -> &str {
            &self.0
        }
    }

    #[tokio::test]
    async fn registering_jobs_only_builds_the_schedule() {
        let manager = QueueManager::new("redis://127.0.0.1:1").await.unwrap();
        let mut scheduler = Scheduler::new(manager);
        let starts = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&starts);
        scheduler
            .schedule("0 0 * * *", "at-midnight", move || {
                called.fetch_add(1, Ordering::SeqCst);
                TestJob("test".into())
            })
            .unwrap();
        assert!(scheduler
            .schedule("0 9 * * MON", "at-midnight", || TestJob("other".into()))
            .is_err());
        assert!(scheduler
            .schedule("bad cron", "bad", || TestJob("test".into()))
            .is_err());
        assert_eq!(starts.load(Ordering::SeqCst), 0);

        let midnight = DateTime::from_timestamp(1_704_067_200, 0).unwrap();
        let job = &scheduler.schedules[0];
        assert_eq!(
            job.due(midnight + chrono::TimeDelta::seconds(37)),
            Some(midnight)
        );
        assert_eq!(job.due(midnight + chrono::TimeDelta::minutes(1)), None);
        assert_eq!(job.due(midnight - chrono::TimeDelta::seconds(1)), None);
    }

    #[tokio::test]
    #[ignore = "requires disposable loopback Redis 7+ via RF_JOBS_TEST_REDIS_URL"]
    async fn scheduled_enqueue_rolls_back_marker_when_redis_rejects_job_required() {
        let url = std::env::var("RF_JOBS_TEST_REDIS_URL")
            .expect("RF_JOBS_TEST_REDIS_URL must point to a disposable Redis");
        let client = redis::Client::open(url.as_str()).unwrap();
        assert!(matches!(
            &client.get_connection_info().addr,
            redis::ConnectionAddr::Tcp(host, _) if host == "127.0.0.1"
        ));
        let mut redis = client.get_multiplexed_async_connection().await.unwrap();
        let manager = QueueManager::new(&url).await.unwrap();
        let mut scheduler = Scheduler::new(manager.clone());
        let namespace = Uuid::new_v4().to_string();
        let queue = format!("schedule-test-{namespace}");
        let queue_key = format!("queue:{queue}");
        let destination = queue.clone();
        scheduler
            .schedule("* * * * * *", "unique", move || {
                TestJob(destination.clone())
            })
            .unwrap();
        let job = &scheduler.schedules[0];
        let slot = Utc::now();
        let marker = occurrence_key(&namespace, &job.name, slot);

        redis::cmd("SET")
            .arg(&queue_key)
            .arg("synthetic wrong type")
            .query_async::<()>(&mut redis)
            .await
            .unwrap();
        assert!(job.enqueue(&manager, &namespace, slot).await.is_err());
        let unchanged: String = redis::cmd("GET")
            .arg(&queue_key)
            .query_async(&mut redis)
            .await
            .unwrap();
        assert_eq!(unchanged, "synthetic wrong type");
        let marked: bool = redis::cmd("EXISTS")
            .arg(&marker)
            .query_async(&mut redis)
            .await
            .unwrap();
        assert!(!marked);
        redis::cmd("DEL")
            .arg(&queue_key)
            .query_async::<()>(&mut redis)
            .await
            .unwrap();

        assert!(job.enqueue(&manager, &namespace, slot).await.unwrap());
        assert!(!job.enqueue(&manager, &namespace, slot).await.unwrap());
        let future = slot + chrono::TimeDelta::minutes(5);
        assert!(job.enqueue(&manager, &namespace, future).await.is_err());
        let another_queue = format!("{queue}-other");
        let other = another_queue.clone();
        let mut other_scheduler = Scheduler::new(manager.clone());
        other_scheduler
            .schedule("* * * * * *", "unique", move || TestJob(other.clone()))
            .unwrap();
        assert!(matches!(
            other_scheduler.schedules[0]
                .enqueue(&manager, &namespace, slot)
                .await,
            Err(SchedulerError::QueueError(QueueError::InvalidConfig(_)))
        ));
        assert_eq!(manager.size(&another_queue).await.unwrap(), 0);
        let (count, jobs) = manager.ready_page(&queue, 0, 10).await.unwrap();
        assert_eq!(count, 1);
        assert_eq!(jobs[0].deserialize::<TestJob>().unwrap().0, queue);
        assert_eq!(jobs[0].attempt, 0);
        let ttl: i64 = redis::cmd("TTL")
            .arg(&marker)
            .query_async(&mut redis)
            .await
            .unwrap();
        assert!((1..=OCCURRENCE_TTL_SECS as i64).contains(&ttl));
        redis::cmd("DEL")
            .arg(&queue_key)
            .arg(&marker)
            .query_async::<()>(&mut redis)
            .await
            .unwrap();
    }
}
