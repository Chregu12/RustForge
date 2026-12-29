use async_trait::async_trait;
use rf_jobs::{
    Job, JobBatch, JobChain, JobContext, JobError, JobRegistry, JobResult, JobRouter,
    JobWithRegistry, QueueError, QueueManager, QueuePriority, SyncQueueManager, WorkerConfig,
    WorkerPool,
};
use serde::{Deserialize, Serialize};
use std::{any::type_name, time::Duration};
use uuid::Uuid;

const TENANT: &str = "tenant-b";

#[derive(Clone, Serialize, Deserialize)]
struct Payload<const TAG: u8> {
    queue: String,
    marker: u8,
    attempts: u32,
}

#[async_trait]
impl<const TAG: u8> Job for Payload<TAG> {
    async fn handle(&self, _: JobContext) -> JobResult {
        Err(JobError::Custom(format!(
            "handler executed marker {}",
            self.marker
        )))
    }

    fn queue(&self) -> &str {
        &self.queue
    }

    fn max_attempts(&self) -> u32 {
        self.attempts
    }

    fn backoff(&self) -> Duration {
        Duration::ZERO
    }
}

#[async_trait]
impl<const TAG: u8> JobWithRegistry for Payload<TAG> {
    fn job_type(&self) -> &'static str {
        type_name::<Self>()
    }

    async fn handle(&self, ctx: JobContext) -> JobResult {
        Job::handle(self, ctx).await
    }
}

fn urls() -> (String, String) {
    let primary = std::env::var("RF_JOBS_TEST_REDIS_URL")
        .expect("set RF_JOBS_TEST_REDIS_URL to a disposable Redis backend");
    let secondary = std::env::var("RF_JOBS_TEST_SECONDARY_REDIS_URL")
        .expect("set RF_JOBS_TEST_SECONDARY_REDIS_URL to a second disposable Redis backend");
    assert_ne!(
        primary, secondary,
        "use two Redis instances or isolated databases"
    );
    (primary, secondary)
}

async fn managers() -> (QueueManager, QueueManager) {
    let (primary, secondary) = urls();
    let manager = QueueManager::new(&primary).await.unwrap();
    manager.register_connection(TENANT, &secondary).unwrap();
    let tenant = manager.for_connection(TENANT).unwrap();
    assert_eq!(manager.connection_name(), "default");
    assert_eq!(tenant.connection_name(), TENANT);
    (manager, tenant)
}

async fn assert_pop<const TAG: u8>(manager: &QueueManager, queue: &str, id: Uuid, marker: u8) {
    let payload = manager.pop_nowait(queue).await.unwrap().unwrap();
    assert_eq!(payload.id, id);
    assert_eq!(payload.queue, queue);
    assert_eq!(
        payload.deserialize::<Payload<TAG>>().unwrap().marker,
        marker
    );
}

#[tokio::test]
#[ignore = "requires two isolated Redis backends via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn named_connection_routing_dispatches_all_async_paths_and_preserves_explicit_selection() {
    let (primary, tenant) = managers().await;
    let base = format!("route-{}", Uuid::new_v4());
    let explicit = format!("{base}-explicit");
    let delayed = format!("{base}-later");
    let home = Payload::<1> {
        queue: format!("{base}-job-default"),
        marker: 17,
        attempts: 1,
    };
    JobRouter::route_to::<Payload<1>>(&base, TENANT);

    let routed_id = primary.dispatch(home.clone()).await.unwrap();
    let explicit_id = primary.dispatch_to(home.clone(), &explicit).await.unwrap();
    let priority_id = primary
        .dispatch_with_priority(home.clone(), QueuePriority::High)
        .await
        .unwrap();
    let low_id = primary
        .dispatch_with_priority(home.clone(), QueuePriority::Low)
        .await
        .unwrap();
    let explicit_priority_id = primary
        .dispatch_on(home.clone(), &explicit, QueuePriority::Low)
        .await
        .unwrap();
    let delayed_id = primary
        .dispatch_later(home.clone(), Duration::ZERO)
        .await
        .unwrap();
    let delayed_explicit_id = primary
        .dispatch_later_to(home.clone(), &delayed, Duration::ZERO)
        .await
        .unwrap();

    primary.move_delayed_jobs().await.unwrap();
    for name in [
        &base,
        &explicit,
        &format!("{base}:high"),
        &format!("{explicit}:low"),
        &delayed,
        &home.queue,
    ] {
        assert_eq!(
            primary.size(name).await.unwrap(),
            0,
            "no routed writes to default: {name}"
        );
    }
    let (left, right) = tokio::join!(tenant.move_delayed_jobs(), tenant.move_delayed_jobs());
    left.unwrap();
    right.unwrap();
    assert_pop::<1>(&tenant, &base, routed_id, 17).await;
    assert_pop::<1>(&tenant, &base, delayed_id, 17).await;
    assert_pop::<1>(&tenant, &delayed, delayed_explicit_id, 17).await;
    assert_pop::<1>(&tenant, &explicit, explicit_id, 17).await;
    for (id, suffix) in [(priority_id, "high"), (low_id, "low")] {
        let priority = tenant
            .pop_with_priority(&base, Duration::from_millis(500))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(priority.id, id);
        assert_eq!(priority.queue, format!("{base}:{suffix}"));
        assert_eq!(priority.deserialize::<Payload<1>>().unwrap().marker, 17);
    }
    assert_pop::<1>(
        &tenant,
        &format!("{explicit}:low"),
        explicit_priority_id,
        17,
    )
    .await;
    assert_eq!(
        tenant.size(&base).await.unwrap(),
        0,
        "delayed jobs must be promoted once"
    );

    let pinned = primary.for_connection("default").unwrap();
    let id = pinned.dispatch(home.clone()).await.unwrap();
    assert_pop::<1>(&primary, &base, id, 17).await;
    assert_eq!(tenant.size(&base).await.unwrap(), 0);

    let other = Payload::<4> {
        queue: home.queue,
        marker: 91,
        attempts: 1,
    };
    let id = tenant.dispatch(other.clone()).await.unwrap();
    assert_pop::<4>(&tenant, &other.queue, id, 91).await;
    assert_eq!(primary.size(&other.queue).await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires two isolated Redis backends via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn synchronous_routing_and_group_dispatch_reject_unknown_or_conflicting_connections() {
    let (primary_url, secondary_url) = urls();
    let base = format!("sync-route-{}", Uuid::new_v4());
    let explicit = format!("{base}-explicit");
    let sync = SyncQueueManager::new(&primary_url).unwrap();
    let primary = sync.inner().clone();
    sync.register_connection(TENANT, &secondary_url).unwrap();
    assert!(matches!(
        sync.register_connection(TENANT, &primary_url),
        Err(QueueError::InvalidConfig(_))
    ));
    assert!(matches!(
        sync.register_connection("default", &secondary_url),
        Err(QueueError::InvalidConfig(_))
    ));
    assert!(matches!(
        sync.for_connection("missing"),
        Err(QueueError::InvalidConfig(_))
    ));
    let tenant = sync.for_connection(TENANT).unwrap();
    let job = Payload::<2> {
        queue: format!("{base}-job-default"),
        marker: 34,
        attempts: 1,
    };

    JobRouter::route_to::<Payload<2>>(&base, "missing");
    for result in [
        sync.dispatch(job.clone()),
        sync.dispatch_to(job.clone(), &explicit),
        sync.dispatch_later(job.clone(), Duration::ZERO),
        sync.dispatch_with_priority(job.clone(), QueuePriority::High),
        sync.dispatch_on(job.clone(), &explicit, QueuePriority::Low),
    ] {
        assert!(
            matches!(result, Err(QueueError::InvalidConfig(message)) if message.contains("missing"))
        );
    }
    primary.move_delayed_jobs().await.unwrap();
    for name in [
        &base,
        &explicit,
        &format!("{base}:high"),
        &format!("{explicit}:low"),
        &job.queue,
    ] {
        assert_eq!(primary.size(name).await.unwrap(), 0);
        assert_eq!(tenant.size(name).unwrap(), 0);
    }

    JobRouter::route_to::<Payload<2>>(&base, TENANT);
    let batch = JobBatch::new().add(job.clone()).unwrap();
    let chain = JobChain::new().then(job.clone()).unwrap();
    assert!(matches!(
        batch.dispatch(&primary).await,
        Err(QueueError::InvalidConfig(_))
    ));
    assert!(matches!(
        chain.dispatch(&primary).await,
        Err(QueueError::InvalidConfig(_))
    ));

    let routed_id = rf_jobs::dispatch(&primary, job.clone()).unwrap();
    let delayed_id = sync
        .dispatch_later_to(job.clone(), &explicit, Duration::ZERO)
        .unwrap();
    let priority_id = sync
        .dispatch_on(job.clone(), &explicit, QueuePriority::High)
        .unwrap();
    let pinned_id = sync
        .for_connection("default")
        .unwrap()
        .dispatch(job)
        .unwrap();
    tenant.inner().move_delayed_jobs().await.unwrap();
    assert_pop::<2>(tenant.inner(), &base, routed_id, 34).await;
    assert_pop::<2>(tenant.inner(), &explicit, delayed_id, 34).await;
    assert_pop::<2>(tenant.inner(), &format!("{explicit}:high"), priority_id, 34).await;
    assert_pop::<2>(&primary, &base, pinned_id, 34).await;
    assert_eq!(primary.size(&explicit).await.unwrap(), 0);
}

async fn wait_for_failure(manager: &QueueManager, id: Uuid) -> rf_jobs::FailedJob {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(job) = manager
                .failed_jobs()
                .await
                .unwrap()
                .into_iter()
                .find(|job| job.payload.id == id)
            {
                break job;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("worker processed the expected job on this Redis connection")
}

#[tokio::test]
#[ignore = "requires two isolated Redis backends via RF_JOBS_TEST_REDIS_URL and RF_JOBS_TEST_SECONDARY_REDIS_URL"]
async fn workers_pop_retry_and_dead_letter_only_on_their_own_redis_connection() {
    let (primary, tenant) = managers().await;
    let queue = format!("worker-route-{}", Uuid::new_v4());
    let mut registry = JobRegistry::new();
    registry.register::<Payload<3>>(type_name::<Payload<3>>());
    let config = WorkerConfig::default()
        .workers(1)
        .queues(&[&queue])
        .sleep(Duration::from_millis(15));
    JobRouter::route_to::<Payload<3>>(&queue, TENANT);
    let sentinel = Payload::<3> {
        queue: queue.clone(),
        marker: 12,
        attempts: 1,
    };
    let pinned = primary.for_connection("default").unwrap();
    let primary_id = pinned.dispatch(sentinel).await.unwrap();
    let routed = Payload::<3> {
        queue: queue.clone(),
        marker: 23,
        attempts: 2,
    };
    let tenant_id = primary
        .dispatch_later(routed, Duration::from_millis(100))
        .await
        .unwrap();

    let mut tenant_worker = WorkerPool::new(config.clone(), tenant.clone(), registry.clone())
        .await
        .unwrap();
    tenant_worker.start().await.unwrap();
    let failed = wait_for_failure(&tenant, tenant_id).await;
    assert_eq!(failed.payload.attempt, 2);
    assert!(failed.error.contains("handler executed marker 23"));
    assert_eq!(
        primary.size(&queue).await.unwrap(),
        1,
        "tenant worker left the default Redis job alone"
    );
    assert!(!primary
        .failed_jobs()
        .await
        .unwrap()
        .iter()
        .any(|job| job.payload.id == tenant_id));
    tenant_worker.shutdown().await.unwrap();

    // Redrive from the originating Redis even if routing has since been changed.
    JobRouter::route_to::<Payload<3>>(&queue, "default");
    rf_jobs::retry_failed(&tenant, tenant_id).unwrap();
    assert_pop::<3>(&tenant, &queue, tenant_id, 23).await;
    assert_eq!(primary.size(&queue).await.unwrap(), 1);
    assert!(!tenant
        .failed_jobs()
        .await
        .unwrap()
        .iter()
        .any(|job| job.payload.id == tenant_id));

    let mut primary_worker = WorkerPool::new(config, pinned, registry).await.unwrap();
    primary_worker.start().await.unwrap();
    let failed = wait_for_failure(&primary, primary_id).await;
    assert_eq!(failed.payload.attempt, 1);
    assert!(failed.error.contains("handler executed marker 12"));
    assert!(!tenant
        .failed_jobs()
        .await
        .unwrap()
        .iter()
        .any(|job| job.payload.id == primary_id));
    primary_worker.shutdown().await.unwrap();
}
