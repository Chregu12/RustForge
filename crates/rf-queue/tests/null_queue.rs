use async_trait::async_trait;
use rf_queue::{
    FailoverQueue, Job, JobMetadata, MemoryQueue, NullQueue, Queue, QueueConfig,
    QueueConfigBuilder, QueueError, QueueFacade, Worker,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Serialize, Deserialize)]
struct DiscardedJob;

#[async_trait]
impl Job for DiscardedJob {
    async fn handle(&self) -> Result<(), QueueError> {
        panic!("a discarded job cannot reach the worker");
    }

    fn job_type(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

#[tokio::test]
async fn explicit_null_dispatches_are_counted_but_never_reserved() {
    let queue = QueueConfig::discard_jobs().build().await.unwrap();
    let facade = QueueFacade::new(queue.clone());
    let first = JobMetadata::new(&DiscardedJob).unwrap();
    let delayed = JobMetadata::new_delayed(&DiscardedJob, Duration::from_secs(30)).unwrap();
    assert_eq!(facade.push(first.clone()).unwrap(), first.id);
    assert_eq!(facade.push_later(delayed.clone()).unwrap(), delayed.id);
    let worker = Worker::new(queue.clone()).register::<DiscardedJob>();
    assert_eq!(worker.discarded_jobs(), Some(2));
    assert!(worker.work_once_outcome().await.unwrap().is_none());
    assert_eq!(facade.discarded_jobs(), Some(2));
    assert!(queue.reserve("default").await.unwrap().is_none());
    assert!(queue.failed().await.unwrap().is_empty());
    assert_eq!(queue.size("default").await.unwrap(), 0);
    assert_eq!(queue.pending_size("default").await.unwrap(), 0);
    assert_eq!(queue.delayed_size("default").await.unwrap(), 0);
    assert_eq!(queue.reserved_size("default").await.unwrap(), 0);
    assert!(queue
        .creation_time_of_oldest_pending_job("default")
        .await
        .unwrap()
        .is_none());
    assert!(matches!(
        queue.retry(first.clone()).await,
        Err(QueueError::JobNotFound(_))
    ));
    assert!(matches!(
        queue.complete(&first.id).await,
        Err(QueueError::JobNotFound(_))
    ));
    assert!(matches!(
        queue.fail(&first.id, "fixture").await,
        Err(QueueError::JobNotFound(_))
    ));
    queue.clear("default").await.unwrap();
    assert_eq!(queue.discarded_jobs(), Some(2));
}

#[tokio::test]
async fn null_requires_opt_in_and_is_rejected_in_failover() {
    assert!(matches!(
        QueueConfigBuilder::new().backend("null").build().await,
        Err(QueueError::ConfigError(_))
    ));
    assert!(matches!(
        QueueConfigBuilder::new()
            .backend("nul")
            .allow_discarding_jobs()
            .build()
            .await,
        Err(QueueError::ConfigError(_))
    ));
    assert_eq!(
        QueueConfigBuilder::new()
            .allow_discarding_jobs()
            .build()
            .await
            .unwrap()
            .discarded_jobs(),
        None
    );
    let queue = QueueConfigBuilder::new()
        .backend("null")
        .allow_discarding_jobs()
        .build()
        .await
        .unwrap();
    assert_eq!(queue.discarded_jobs(), Some(0));
    let null = Arc::new(NullQueue::discard_jobs());
    let memory = Arc::new(MemoryQueue::new());
    let job = JobMetadata::new(&DiscardedJob).unwrap();
    let failover = FailoverQueue::with_default_timeout(memory.clone(), null.clone());
    assert!(matches!(
        failover.push(job.clone()).await,
        Err(QueueError::ConfigError(_))
    ));
    let failover = FailoverQueue::with_default_timeout(null.clone(), memory.clone());
    assert!(matches!(
        failover.push(job).await,
        Err(QueueError::ConfigError(_))
    ));
    assert_eq!(memory.size("default").await.unwrap(), 0);
    assert_eq!(null.discarded_jobs(), Some(0));
}
