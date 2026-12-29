use rf_queue::{
    async_trait::async_trait, Job, JobHandler, JobMetadata, Jobs, MemoryQueue, Queue, QueueError,
    WorkOutcome, Worker,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

#[derive(Serialize, Deserialize, Job)]
#[job(
    queue = "worker-default",
    connection = if self.named { "declared" } else { "another" },
    tries = 3,
    timeout = 1,
    fail_on_timeout = true,
    backoff = [1, 2],
)]
struct Task {
    named: bool,
}

#[async_trait]
impl JobHandler for Task {
    async fn handle(&self) -> Result<(), QueueError> {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn declared_job_connection_and_fatal_timeout_survive_real_dispatch() {
    let selected: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let other: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::register_connection("declared", selected.clone()).unwrap();
    Jobs::register_connection("another", other.clone()).unwrap();
    Jobs::route_connection::<Task>("another").unwrap();
    let job = Task { named: true };
    let metadata = JobMetadata::new(&job).unwrap();
    assert_eq!(metadata.max_attempts, Some(3));
    assert_eq!(metadata.backoff_secs, vec![1, 2]);
    assert!(metadata.fail_on_timeout);
    assert_eq!(metadata.timeout_secs, 1);

    let mut json = serde_json::to_value(&metadata).unwrap();
    json.as_object_mut().unwrap().remove("fail_on_timeout");
    json.as_object_mut().unwrap().remove("max_attempts");
    assert!(
        !serde_json::from_value::<JobMetadata>(json)
            .unwrap()
            .fail_on_timeout
    );
    let id = job.dispatch_now().unwrap();
    Jobs::enqueue(Task { named: true }, Some("override"), Duration::ZERO)
        .await
        .unwrap();
    Jobs::dispatch_on(Task { named: true }, "another", "explicit").unwrap();
    assert_eq!(selected.size("worker-default").await.unwrap(), 1);
    assert_eq!(selected.size("override").await.unwrap(), 1);
    assert_eq!(other.size("worker-default").await.unwrap(), 0);
    assert_eq!(other.size("explicit").await.unwrap(), 1);

    let worker = Worker::new(selected.clone())
        .queues(vec!["worker-default".into()])
        .register::<Task>();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    assert_eq!(selected.delayed_size("worker-default").await.unwrap(), 0);
    let [failed] = selected.failed().await.unwrap().try_into().unwrap();
    assert_eq!(failed.id, id);
    assert_eq!(failed.attempts, 1);
    assert!(failed.fail_on_timeout);
    assert!(failed.last_error.unwrap().contains("timeout after 1s"));
}

#[derive(Serialize, Deserialize, Job)]
#[job(tries = 2, fail_on_timeout = true, backoff = 0)]
struct ReturnedTimeout;

#[async_trait]
impl JobHandler for ReturnedTimeout {
    async fn handle(&self) -> Result<(), QueueError> {
        Err(QueueError::Timeout(1))
    }
}

#[tokio::test]
async fn handler_reported_timeout_does_not_consume_the_worker_deadline_policy() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    ReturnedTimeout.dispatch(&queue).await.unwrap();
    let worker = Worker::new(queue.clone()).register::<ReturnedTimeout>();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );
    assert_eq!(queue.pending_size("default").await.unwrap(), 1);
    assert!(queue.failed().await.unwrap().is_empty());
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    assert_eq!(queue.failed().await.unwrap()[0].attempts, 2);
    assert!(worker.work_once_outcome().await.unwrap().is_none());
}

#[cfg(feature = "database")]
#[tokio::test]
async fn tries_counts_total_executions_across_database_reservations() {
    use rf_queue::drivers::database::{get_migration_sql, get_reservation_migration_sql};
    use sea_orm::{ConnectionTrait, Database};
    let db = Database::connect("sqlite::memory:").await.unwrap();
    for ddl in [get_migration_sql("sqlite"), get_reservation_migration_sql()] {
        db.execute_unprepared(ddl).await.unwrap();
    }
    let driver = Arc::new(
        rf_queue::DatabaseQueue::new(db, "declared-tries".into())
            .with_reservation_timeout(Duration::from_secs(2))
            .unwrap(),
    );
    let queue: Arc<dyn Queue> = driver.clone();
    ReturnedTimeout.dispatch(&queue).await.unwrap();
    let worker = Worker::new(queue).register::<ReturnedTimeout>();

    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried)
    );
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Failed)
    );
    assert!(worker.work_once_outcome().await.unwrap().is_none());
    let failures = driver.list_failed(Some("default")).await.unwrap();
    assert_eq!(failures.len(), 1);
    let job: JobMetadata = serde_json::from_str(&failures[0].payload).unwrap();
    assert_eq!(job.max_attempts, Some(2));
}
