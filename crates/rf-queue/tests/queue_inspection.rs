use async_trait::async_trait;
use rf_queue::{FailoverQueue, Job, JobMetadata, JobOutcome, Jobs, MemoryQueue, Queue, QueueError};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

#[derive(Serialize, Deserialize)]
struct Event;

#[async_trait]
impl Job for Event {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
    fn job_type(&self) -> &'static str {
        "inspect_event"
    }
}

fn job(queue: &str, delay: bool) -> JobMetadata {
    let mut job = if delay {
        JobMetadata::new_delayed(&Event, Duration::from_secs(3600)).unwrap()
    } else {
        JobMetadata::new(&Event).unwrap()
    };
    job.queue = queue.to_owned();
    job
}

async fn lifecycle(driver: &dyn Queue, observer: &dyn Queue) {
    let name = "inspection";
    assert!(observer
        .creation_time_of_oldest_pending_job(name)
        .await
        .unwrap()
        .is_none());
    let mut oldest = job(name, false);
    oldest.created_at -= chrono::Duration::seconds(10);
    let created = oldest.created_at;
    let first = driver.push(oldest).await.unwrap();
    driver.push(job("other", false)).await.unwrap();
    driver.push(job(name, true)).await.unwrap();
    let next = job(name, false);
    let newer = next.created_at;
    let second = driver.push(next).await.unwrap();
    for _ in 0..2 {
        assert_eq!(observer.pending_size(name).await.unwrap(), 2);
        assert_eq!(observer.delayed_size(name).await.unwrap(), 1);
        assert_eq!(observer.reserved_size(name).await.unwrap(), 0);
        assert_eq!(
            observer
                .creation_time_of_oldest_pending_job(name)
                .await
                .unwrap(),
            Some(created)
        );
    }
    let a = driver.reserve_job(name).await.unwrap().unwrap();
    assert_eq!(a.metadata().id, first);
    assert_eq!(
        observer
            .creation_time_of_oldest_pending_job(name)
            .await
            .unwrap(),
        Some(newer)
    );
    let b = observer.reserve_job(name).await.unwrap().unwrap();
    assert_eq!(b.metadata().id, second);
    assert_eq!(observer.pending_size(name).await.unwrap(), 0);
    assert_eq!(observer.reserved_size(name).await.unwrap(), 2);
    assert_eq!(driver.reserved_size(name).await.unwrap(), 2);
    assert_eq!(driver.reserved_size("other").await.unwrap(), 0);
    assert_eq!(driver.pending_size("other").await.unwrap(), 1);
    assert_eq!(
        observer
            .creation_time_of_oldest_pending_job(name)
            .await
            .unwrap(),
        None
    );
    observer.finish_job(b, JobOutcome::Completed).await.unwrap();
    driver
        .finish_job(a, JobOutcome::Failed("terminal".into()))
        .await
        .unwrap();
    assert_eq!(observer.reserved_size(name).await.unwrap(), 0);
    assert_eq!(observer.delayed_size(name).await.unwrap(), 1);
    driver.clear(name).await.unwrap();
    driver.clear("other").await.unwrap();
    assert_eq!(observer.delayed_size(name).await.unwrap(), 0);
}

#[tokio::test]
async fn memory_and_failover_inspection_preserve_dispatch_order() {
    let primary = Arc::new(MemoryQueue::new());
    lifecycle(&*primary, primary.as_ref()).await;
    let backup = Arc::new(MemoryQueue::new());
    let failover = Arc::new(FailoverQueue::with_default_timeout(
        primary.clone(),
        backup.clone(),
    ));
    let mut old = job("orders", false);
    old.created_at -= chrono::Duration::seconds(30);
    let time = old.created_at;
    backup.push(old).await.unwrap();
    primary.push(job("orders", false)).await.unwrap();
    primary.push(job("orders", true)).await.unwrap();
    backup.push(job("orders", true)).await.unwrap();
    Jobs::set_queue(failover.clone());
    assert_eq!(Jobs::pending_size("orders").await.unwrap(), 2);
    assert_eq!(Jobs::delayed_size("orders").await.unwrap(), 2);
    assert_eq!(
        Jobs::creation_time_of_oldest_pending_job("orders")
            .await
            .unwrap(),
        Some(time)
    );
    let item = failover.reserve_job("orders").await.unwrap().unwrap();
    assert_eq!(Jobs::reserved_size("orders").await.unwrap(), 1);
    assert_eq!(Jobs::pending_size("orders").await.unwrap(), 1);
    failover
        .finish_job(item, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(Jobs::reserved_size("orders").await.unwrap(), 0);
}

#[cfg(feature = "redis-backend")]
#[tokio::test]
#[ignore = "requires RF_QUEUE_TEST_REDIS_URL on a disposable Redis service"]
async fn redis_inspection_includes_both_legacy_and_lease_reservations() {
    use rf_queue::RedisQueue;
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").unwrap();
    let namespace = format!("inspection-{}", uuid::Uuid::new_v4());
    let legacy = RedisQueue::new(&url, &namespace).await.unwrap();
    let leased = RedisQueue::new(&url, &namespace)
        .await
        .unwrap()
        .with_reservation_timeout(Duration::from_secs(45))
        .unwrap();
    lifecycle(&legacy, &leased).await;
}
