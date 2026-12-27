use rf::background::queue::{
    async_trait::async_trait, Job, JobHandler, JobMetadata, Jobs, MemoryQueue, Queue, QueueError,
    Worker,
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

static RUNS: AtomicUsize = AtomicUsize::new(0);

#[derive(Serialize, Deserialize, Job)]
#[job(
    runtime = rf::background::queue,
    name = "notify",
    queue = if self.use_named_queue { "notifications" } else { "default" },
    max_retries = 4,
    timeout = 15,
    priority = 7,
    groups = ["customers", "fallback"],
)]
struct Notify {
    customer: usize,
    use_named_queue: bool,
}

#[async_trait]
impl JobHandler for Notify {
    async fn handle(&self) -> Result<(), QueueError> {
        RUNS.fetch_add(self.customer, Ordering::Relaxed);
        Ok(())
    }
}

#[tokio::test]
async fn configured_job_routes_and_executes_with_real_metadata() {
    let job = Notify {
        customer: 42,
        use_named_queue: true,
    };
    let metadata = JobMetadata::new(&job).unwrap();
    assert_eq!(metadata.job_type, "notify");
    assert_eq!(metadata.queue, "notifications");
    assert_eq!(metadata.max_retries, 4);
    assert_eq!(metadata.timeout_secs, 15);
    assert_eq!(metadata.priority, 7);
    assert_eq!(job.timeout(), Duration::from_secs(15));
    assert_eq!(job.routing_groups(), ["customers", "fallback"]);

    let default: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let routed: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::set_queue(Arc::clone(&default));
    Jobs::register_connection("customers-runtime", Arc::clone(&routed)).unwrap();
    Jobs::route_group("customers", Some("members"), Some("customers-runtime")).unwrap();
    Jobs::route_group("fallback", Some("fallback"), None).unwrap();
    let id = Jobs::dispatch(job).unwrap();
    assert!(!id.is_empty());
    Jobs::dispatch(Notify {
        customer: 3,
        use_named_queue: false,
    })
    .unwrap();
    assert_eq!(default.size("notifications").await.unwrap(), 0);
    assert_eq!(default.size("fallback").await.unwrap(), 0);
    assert_eq!(routed.size("members").await.unwrap(), 1);
    assert_eq!(routed.size("notifications").await.unwrap(), 1);

    let worker = Worker::new(Arc::clone(&routed))
        .queues(vec!["members".to_owned(), "notifications".to_owned()])
        .register::<Notify>();
    assert!(worker.work_once().await.unwrap());
    assert!(worker.work_once().await.unwrap());
    assert_eq!(RUNS.load(Ordering::Relaxed), 45);
    assert!(!worker.work_once().await.unwrap());
}

#[derive(Serialize, Deserialize, Job)]
#[job(
    runtime = rf::background::queue,
    queue = "deadline",
    retries = 0,
    timeout = 1,
)]
struct SlowJob;

#[async_trait]
impl JobHandler for SlowJob {
    async fn handle(&self) -> Result<(), QueueError> {
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_derived_timeout_stops_the_worker_and_records_the_failure() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    SlowJob.dispatch(&queue).await.unwrap();
    let worker = Worker::new(Arc::clone(&queue))
        .queues(vec!["deadline".to_owned()])
        .register::<SlowJob>();

    assert!(
        tokio::time::timeout(Duration::from_secs(5), worker.work_once())
            .await
            .expect("the worker uses the timeout declared on the job")
            .unwrap()
    );
    let failures = queue.failed().await.unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].timeout_secs, 1);
    let error = QueueError::Timeout(1).to_string();
    assert_eq!(failures[0].last_error.as_deref(), Some(error.as_str()));
    assert!(!worker.work_once().await.unwrap());
}
