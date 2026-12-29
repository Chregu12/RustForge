use rf_queue::{
    EnqueuePolicy, Job, JobHandler, JobMetadata, JobOutcome, JobReservation, MemoryQueue, Queue,
    QueueError,
};
use serde::{Deserialize, Serialize};
use std::{sync::Arc, time::Duration};

#[derive(Clone, Serialize, Deserialize, Job)]
#[job(unique_for = 60, backoff = 0)]
struct Unique(u64);

#[rf_queue::async_trait::async_trait]
impl JobHandler for Unique {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Job)]
#[job(unique_for = 60, unique_id = self.0)]
struct ScopedUnique(u64);

#[rf_queue::async_trait::async_trait]
impl JobHandler for ScopedUnique {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Job)]
#[job(debounce_for = 1, backoff = 0)]
struct Debounced(u64);

#[rf_queue::async_trait::async_trait]
impl JobHandler for Debounced {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

async fn ready(queue: &dyn Queue, name: &str) -> JobReservation {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(job) = queue.reserve_job(name).await.unwrap() {
                return job;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap()
}

async fn policies(first: Arc<dyn Queue>, second: Arc<dyn Queue>) {
    let initial = JobMetadata::new(&Unique(0)).unwrap();
    let another = JobMetadata::new(&Unique(1)).unwrap();
    let (a, b) = tokio::join!(first.push(initial), second.push(another.clone()));
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(first.size("default").await.unwrap(), 1);

    let reservation = ready(second.as_ref(), "default").await;
    let owner_id = reservation.metadata().id.clone();
    assert_eq!(first.push(another.clone()).await.unwrap(), owner_id);
    second
        .finish_job(reservation, JobOutcome::Retry("fixture retry".into()))
        .await
        .unwrap();
    assert_eq!(first.push(another.clone()).await.unwrap(), owner_id);
    let retried = ready(first.as_ref(), "default").await;
    assert_eq!(retried.metadata().id, owner_id);
    first
        .finish_job(retried, JobOutcome::Failed("terminal".into()))
        .await
        .unwrap();

    let mut early_unlock = JobMetadata::new(&Unique(2)).unwrap();
    if let Some(EnqueuePolicy::Unique {
        until_processing, ..
    }) = &mut early_unlock.enqueue_policy
    {
        *until_processing = true;
    }
    assert_eq!(
        second.push(early_unlock.clone()).await.unwrap(),
        early_unlock.id
    );
    let older_receipt = ready(first.as_ref(), "default").await;
    let successor = JobMetadata::new(&Unique(3)).unwrap();
    assert_eq!(second.push(successor.clone()).await.unwrap(), successor.id);
    first
        .finish_job(older_receipt, JobOutcome::Completed)
        .await
        .unwrap();
    let prospective_duplicate = JobMetadata::new(&Unique(4)).unwrap();
    assert_eq!(
        first.push(prospective_duplicate).await.unwrap(),
        successor.id
    );
    let successor = ready(second.as_ref(), "default").await;
    second
        .finish_job(successor, JobOutcome::Completed)
        .await
        .unwrap();

    let old = JobMetadata::new(&Debounced(0)).unwrap();
    first.push(old).await.unwrap();
    let latest = JobMetadata::new(&Debounced(1)).unwrap();
    assert_eq!(second.push(latest.clone()).await.unwrap(), latest.id);
    assert_eq!(first.delayed_size("default").await.unwrap(), 1);
    let incoming = ready(first.as_ref(), "default").await;
    assert_eq!(incoming.metadata().deserialize::<Debounced>().unwrap().0, 1);
    assert_eq!(incoming.attempt_number(), 1);

    // The first delivery is already running. A new dispatch must suppress any
    // later retry of that superseded delivery while allowing the new job.
    let now = JobMetadata::new_delayed(&Debounced(2), Duration::ZERO).unwrap();
    second.push(now).await.unwrap();
    first
        .finish_job(incoming, JobOutcome::Retry("superseded".into()))
        .await
        .unwrap();
    let newest = ready(second.as_ref(), "default").await;
    assert_eq!(newest.metadata().deserialize::<Debounced>().unwrap().0, 2);
    second
        .finish_job(newest, JobOutcome::Completed)
        .await
        .unwrap();
    assert_eq!(first.size("default").await.unwrap(), 0);
    assert_eq!(first.delayed_size("default").await.unwrap(), 0);
    assert_eq!(first.reserved_size("default").await.unwrap(), 0);
    let account_one = JobMetadata::new(&ScopedUnique(1)).unwrap();
    let account_two = JobMetadata::new(&ScopedUnique(2)).unwrap();
    first.push(account_one.clone()).await.unwrap();
    first.push(account_two.clone()).await.unwrap();
    let duplicate = JobMetadata::new(&ScopedUnique(1)).unwrap();
    assert_eq!(second.push(duplicate).await.unwrap(), account_one.id);
    assert_eq!(first.size("default").await.unwrap(), 2);
    first.clear("default").await.unwrap();

    let mut early_expiry = JobMetadata::new(&Unique(5)).unwrap();
    early_expiry.enqueue_policy = Some(EnqueuePolicy::Unique {
        seconds: 1,
        until_processing: false,
        key: String::new(),
    });
    first.push(early_expiry.clone()).await.unwrap();
    let expired = ready(first.as_ref(), "default").await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let replacement = JobMetadata::new(&Unique(6)).unwrap();
    assert_eq!(
        second.push(replacement.clone()).await.unwrap(),
        replacement.id
    );
    first
        .finish_job(expired, JobOutcome::Completed)
        .await
        .unwrap();
    let duplicate = JobMetadata::new(&Unique(7)).unwrap();
    assert_eq!(first.push(duplicate).await.unwrap(), replacement.id);
    first.clear("default").await.unwrap();
}

#[tokio::test]
async fn memory_enqueue_enforces_unique_and_debounce_policies() {
    let queue = Arc::new(MemoryQueue::new());
    policies(queue.clone(), queue).await;
}

#[cfg(feature = "redis-backend")]
#[tokio::test]
#[ignore = "requires RF_QUEUE_TEST_REDIS_URL on loopback"]
async fn redis_enqueue_policies_are_shared_across_independent_producer_pools() {
    use rf_queue::RedisQueue;
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").unwrap();
    assert!(url
        .strip_prefix("redis://127.0.0.1:")
        .is_some_and(|port| port.parse::<u16>().is_ok()));

    for leased in [false, true] {
        let prefix = format!("rf-enqueue-policy-{}", uuid::Uuid::new_v4());
        let mut first = RedisQueue::new(&url, &prefix).await.unwrap();
        let mut second = RedisQueue::new(&url, &prefix).await.unwrap();
        if leased {
            first = first
                .with_reservation_timeout(Duration::from_secs(1))
                .unwrap();
            second = second
                .with_reservation_timeout(Duration::from_secs(1))
                .unwrap();
        }
        policies(Arc::new(first), Arc::new(second)).await;
    }
}
