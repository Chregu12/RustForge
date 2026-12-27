use super::*;
use std::{
    future::pending,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::{
    sync::{oneshot, Notify},
    time::{sleep, timeout},
};
use uuid::Uuid;

fn redis_test_url() -> String {
    std::env::var("RF_SCHEDULER_TEST_REDIS_URL")
        .expect("RF_SCHEDULER_TEST_REDIS_URL must point to a disposable Redis")
}

struct CountingTask {
    starts: Arc<AtomicUsize>,
    block: Option<Arc<Notify>>,
}

#[async_trait]
impl Task for CountingTask {
    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        if let Some(started) = &self.block {
            started.notify_one();
            pending::<()>().await;
        }
        Ok(())
    }

    fn name(&self) -> &str {
        "default-name"
    }

    fn prevent_overlap(&self) -> bool {
        false
    }
}

async fn worker(
    namespace: &str,
    ttl: Duration,
    starts: &Arc<AtomicUsize>,
    block: Option<Arc<Notify>>,
    one_server: bool,
) -> Scheduler {
    let scheduler = Scheduler::new()
        .with_redis_locking(
            &redis_test_url(),
            RedisLockConfig::new(namespace).with_lease_ttl(ttl),
        )
        .await
        .unwrap();
    let mut builder = scheduler
        .schedule_builder()
        .name("shared-task")
        .with_cron("* * * * * *")
        .without_overlapping();
    if one_server {
        builder = builder.on_one_server();
    }
    builder
        .schedule(
            &scheduler,
            CountingTask {
                starts: starts.clone(),
                block,
            },
        )
        .await
        .unwrap();
    scheduler
}

#[tokio::test]
#[ignore = "requires RF_SCHEDULER_TEST_REDIS_URL"]
async fn redis_scheduler_elects_one_worker_per_occurrence() {
    let namespace = Uuid::new_v4().to_string();
    let starts = Arc::new(AtomicUsize::new(0));
    let ttl = Duration::from_secs(3);
    let worker_a = worker(&namespace, ttl, &starts, None, true).await;
    let worker_b = worker(&namespace, ttl, &starts, None, true).await;
    let slot = Timestamp::now();
    let window = Duration::from_millis(650);
    let (a, b) = tokio::join!(
        worker_a.run_until(sleep(window), || slot),
        worker_b.run_until(sleep(window), || slot),
    );
    a.unwrap();
    b.unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    worker(&namespace, ttl, &starts, None, true)
        .await
        .run_until(sleep(window), || slot)
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);
}

#[tokio::test]
#[ignore = "requires RF_SCHEDULER_TEST_REDIS_URL"]
async fn redis_overlap_lease_is_renewed_and_released_during_shutdown() {
    let namespace = Uuid::new_v4().to_string();
    let starts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let ttl = Duration::from_millis(1200);
    let runner = worker(&namespace, ttl, &starts, Some(Arc::clone(&started)), false).await;
    let contender = worker(&namespace, ttl, &starts, None, false).await;
    let slot = Timestamp::now();
    let (stop, stopped) = oneshot::channel();
    let runner = tokio::spawn(runner.run_until(async { stopped.await.unwrap() }, move || slot));

    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    sleep(ttl * 2).await;
    contender
        .run_until(sleep(Duration::from_millis(400)), || slot)
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    stop.send(()).unwrap();
    timeout(Duration::from_secs(5), runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    worker(&namespace, ttl, &starts, None, false)
        .await
        .run_until(sleep(Duration::from_millis(400)), || slot)
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
#[ignore = "requires RF_SCHEDULER_TEST_REDIS_URL"]
async fn redis_expired_owner_cannot_release_a_replacement_lease() {
    let namespace = Uuid::new_v4().to_string();
    let url = redis_test_url();
    let ttl = Duration::from_millis(1200);
    let first = redis_locks::RedisLocks::connect(
        &url,
        RedisLockConfig::new(&namespace).with_lease_ttl(ttl),
    )
    .await
    .unwrap();
    let second = redis_locks::RedisLocks::connect(
        &url,
        RedisLockConfig::new(&namespace).with_lease_ttl(ttl),
    )
    .await
    .unwrap();
    let slot = Timestamp::now();
    let options = (true, false);
    let old_lease = first
        .claim("shared-task", slot, options)
        .await
        .unwrap()
        .unwrap();
    assert!(second
        .claim("shared-task", slot, options)
        .await
        .unwrap()
        .is_none());

    sleep(ttl + Duration::from_millis(150)).await;
    let new_lease = second
        .claim("shared-task", slot, options)
        .await
        .unwrap()
        .unwrap();
    old_lease.release().await.unwrap();
    assert!(first
        .claim("shared-task", slot, options)
        .await
        .unwrap()
        .is_none());
    new_lease.release().await.unwrap();
    assert!(first
        .claim("shared-task", slot, options)
        .await
        .unwrap()
        .unwrap()
        .release()
        .await
        .is_ok());
}

#[tokio::test]
#[ignore = "requires RF_SCHEDULER_TEST_REDIS_URL"]
async fn redis_overlap_lease_expires_after_scheduler_abort() {
    let namespace = Uuid::new_v4().to_string();
    let starts = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(Notify::new());
    let ttl = Duration::from_secs(2);
    let runner = worker(&namespace, ttl, &starts, Some(Arc::clone(&started)), false).await;
    let contender = worker(&namespace, ttl, &starts, None, false).await;
    let successor = worker(&namespace, ttl, &starts, None, false).await;
    let slot = Timestamp::now();
    let runner = tokio::spawn(runner.run_until(pending(), move || slot));
    timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();

    runner.abort();
    assert!(runner.await.unwrap_err().is_cancelled());
    contender
        .run_until(sleep(Duration::from_millis(400)), || slot)
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    sleep(ttl).await;
    successor
        .run_until(sleep(Duration::from_millis(400)), || slot)
        .await
        .unwrap();
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
#[ignore = "requires disposable loopback Redis via RF_SCHEDULER_TEST_REDIS_URL"]
async fn redis_due_reports_conditions_and_skips_already_claimed_slot_required() {
    let url = redis_test_url();
    let client = redis::Client::open(url.as_str()).unwrap();
    assert!(matches!(
        &client.get_connection_info().addr,
        redis::ConnectionAddr::Tcp(host, _)
            | redis::ConnectionAddr::TcpTls { host, insecure: false, .. }
                if host == "127.0.0.1"
    ));
    let namespace = Uuid::new_v4().to_string();
    let starts = Arc::new(AtomicUsize::new(0));
    let rejecting = Scheduler::new()
        .with_redis_locking(&url, RedisLockConfig::new(&namespace))
        .await
        .unwrap();
    let ttl = Duration::from_secs(3);
    let accepting = worker(&namespace, ttl, &starts, None, true).await;
    let replica = worker(&namespace, ttl, &starts, None, true).await;
    rejecting
        .schedule_builder()
        .name("shared-task")
        .every_second()
        .on_one_server()
        .skip(|| true)
        .schedule(
            &rejecting,
            CountingTask {
                starts: Arc::clone(&starts),
                block: None,
            },
        )
        .await
        .unwrap();

    let slot = Timestamp::now() - jiff::SignedDuration::from_secs(2);
    let reports = rejecting.run_due_at(slot).await.unwrap();
    assert!(matches!(
        reports[0].outcome,
        TaskRunOutcome::Skipped(TaskSkipReason::Condition)
    ));
    let reports = accepting.run_due_at(slot).await.unwrap();
    assert!(matches!(reports[0].outcome, TaskRunOutcome::Completed));
    let reports = replica.run_due_at(slot).await.unwrap();
    assert!(matches!(
        reports[0].outcome,
        TaskRunOutcome::Skipped(TaskSkipReason::RedisClaimUnavailable)
    ));
    assert_eq!(starts.load(Ordering::SeqCst), 1);

    let next = slot + jiff::SignedDuration::from_secs(1);
    let (a, b) = tokio::join!(accepting.run_due_at(next), replica.run_due_at(next));
    let outcomes: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(
        outcomes
            .iter()
            .filter(|report| matches!(report.outcome, TaskRunOutcome::Completed))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|report| matches!(
                report.outcome,
                TaskRunOutcome::Skipped(TaskSkipReason::RedisClaimUnavailable)
            ))
            .count(),
        1
    );
    assert_eq!(starts.load(Ordering::SeqCst), 2);
}
