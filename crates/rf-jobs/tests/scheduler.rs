use async_trait::async_trait;
use deadpool_redis::redis::{Client, ConnectionAddr};
use jiff::Timestamp;
use rf_jobs::{
    Job, JobContext, JobRegistry, JobResult, JobRouter, JobWithRegistry, QueueManager, Scheduler,
    TimeZone, WorkerConfig, WorkerPool,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use uuid::Uuid;

static HANDLED: AtomicU32 = AtomicU32::new(0);
const TENANT: &str = "scheduler-worker";

#[derive(Clone, Serialize, Deserialize)]
struct ScheduledReceipt {
    count: u32,
}

#[async_trait]
impl Job for ScheduledReceipt {
    async fn handle(&self, _: JobContext) -> JobResult {
        HANDLED.fetch_add(self.count, Ordering::SeqCst);
        Ok(())
    }
}

#[async_trait]
impl JobWithRegistry for ScheduledReceipt {
    fn job_type(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    async fn handle(&self, ctx: JobContext) -> JobResult {
        Job::handle(self, ctx).await
    }
}

fn redis_url(name: &str) -> String {
    let url = std::env::var(name).expect("configure a disposable Redis backend");
    let client = Client::open(url.as_str()).unwrap();
    assert!(matches!(
        &client.get_connection_info().addr,
        ConnectionAddr::Tcp(host, _) if host == "127.0.0.1"
    ));
    url
}

async fn wait_for_size(manager: &QueueManager, queue: &str, expected: u64) {
    timeout(Duration::from_secs(3), async {
        loop {
            if manager.size(queue).await.unwrap() >= expected {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("due schedule did not reach its Redis queue");
    assert_eq!(manager.size(queue).await.unwrap(), expected);
}

fn scheduler(manager: &QueueManager, namespace: &str, cron: &str, name: &str) -> Scheduler {
    let mut scheduler = Scheduler::new(manager.clone());
    scheduler.set_namespace(namespace).unwrap();
    scheduler
        .schedule_in(TimeZone::get("Asia/Kathmandu").unwrap(), cron, name, || {
            ScheduledReceipt { count: 3 }
        })
        .unwrap();
    scheduler
}

#[tokio::test]
#[ignore = "requires isolated loopback Redis 7+ via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn due_scheduled_jobs_enqueue_once_across_replicas_and_execute_on_routed_worker_required() {
    let primary_url = redis_url("RF_JOBS_TEST_REDIS_URL");
    let secondary_url = redis_url("RF_JOBS_TEST_SECONDARY_REDIS_URL");
    assert_ne!(primary_url, secondary_url);
    let first_manager = QueueManager::new(&primary_url).await.unwrap();
    first_manager
        .register_connection(TENANT, &secondary_url)
        .unwrap();
    let second_manager = QueueManager::new(&primary_url).await.unwrap();
    second_manager
        .register_connection(TENANT, &secondary_url)
        .unwrap();
    let tenant = second_manager.for_connection(TENANT).unwrap();
    let namespace = Uuid::new_v4().to_string();
    let queue = format!("scheduler-receipts-{namespace}");
    JobRouter::route_to::<ScheduledReceipt>(&queue, TENANT);

    let second = Timestamp::now().as_second().rem_euclid(60) as u64;
    if second >= 50 {
        sleep(Duration::from_secs(60 - second)).await;
    }
    let now = jiff::Timestamp::now().to_zoned(TimeZone::get("Asia/Kathmandu").unwrap());
    let cron = format!("{} {} * * *", now.minute(), now.hour());
    let mut first = scheduler(&first_manager, &namespace, &cron, "receipt");
    let mut second = scheduler(&second_manager, &namespace, &cron, "receipt");
    assert_eq!(tenant.size(&queue).await.unwrap(), 0);

    first.start().await.unwrap();
    second.start().await.unwrap();
    assert!(second
        .schedule(&cron, "too-late", || ScheduledReceipt { count: 0 })
        .is_err());
    wait_for_size(&tenant, &queue, 1).await;
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
    assert_eq!(tenant.size(&queue).await.unwrap(), 1);
    assert_eq!(first_manager.size(&queue).await.unwrap(), 0);

    let mut restart = scheduler(&second_manager, &namespace, &cron, "receipt");
    let mut another_schedule = scheduler(&second_manager, &namespace, &cron, "another-receipt");
    restart.start().await.unwrap();
    another_schedule.start().await.unwrap();
    wait_for_size(&tenant, &queue, 2).await;
    restart.shutdown().await.unwrap();
    another_schedule.shutdown().await.unwrap();
    let mut other_app = scheduler(
        &second_manager,
        &format!("{namespace}-independent"),
        &cron,
        "receipt",
    );
    other_app.start().await.unwrap();
    wait_for_size(&tenant, &queue, 3).await;
    other_app.shutdown().await.unwrap();

    let (count, entries) = tenant.ready_page(&queue, 0, 10).await.unwrap();
    assert_eq!(count, 3);
    let ids: std::collections::HashSet<_> = entries.iter().map(|entry| entry.id).collect();
    assert_eq!(ids.len(), 3);
    assert!(entries
        .iter()
        .all(|entry| entry.deserialize::<ScheduledReceipt>().unwrap().count == 3));

    let mut registry = JobRegistry::new();
    registry.register::<ScheduledReceipt>(std::any::type_name::<ScheduledReceipt>());
    let mut worker = WorkerPool::new(
        WorkerConfig::default().workers(1).queues(&[&queue]),
        tenant.clone(),
        registry,
    )
    .await
    .unwrap();
    worker.start().await.unwrap();
    timeout(Duration::from_secs(3), async {
        while HANDLED.load(Ordering::SeqCst) < 9 {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("worker did not execute the scheduled payloads");
    worker.shutdown().await.unwrap();
    assert_eq!(HANDLED.load(Ordering::SeqCst), 9);
    assert_eq!(tenant.size(&queue).await.unwrap(), 0);
}
