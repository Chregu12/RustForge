#![cfg(feature = "redis-backend")]

use rf_queue::{
    async_trait::async_trait, drivers::failover::FailoverQueue, Job, MemoryQueue, Queue,
    QueueError, RedisQueue, WorkOutcome, Worker,
};
use serde::{Deserialize, Serialize};
use std::{net::SocketAddr, sync::Arc, time::Duration};

#[derive(Serialize, Deserialize)]
struct JobProbe;

#[async_trait]
impl Job for JobProbe {
    fn job_type(&self) -> &'static str {
        "redis-failover-probe"
    }

    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires RF_QUEUE_FAILOVER_TEST_ADDR pointing to an isolated loopback Redis server"]
async fn redis_failure_and_recovery_keep_each_real_job_on_its_originating_driver() {
    let address: SocketAddr = std::env::var("RF_QUEUE_FAILOVER_TEST_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let user = format!("queue-fixture-{suffix}");
    let url = format!("redis://{address}");
    let mut control = redis::Client::open(url)
        .unwrap()
        .get_multiplexed_async_connection()
        .await
        .unwrap();
    let primary: Arc<dyn Queue> = Arc::new(
        RedisQueue::connect_lazy(
            &format!("redis://{user}:fixture-password@{address}"),
            &format!("rf-queue-failover-{suffix}"),
        )
        .unwrap()
        .with_reservation_timeout(Duration::from_secs(10))
        .unwrap(),
    );
    let fallback: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    let failover: Arc<dyn Queue> = Arc::new(FailoverQueue::new(
        primary.clone(),
        fallback.clone(),
        Duration::from_secs(1),
    ));

    // The driver starts before its Redis account is even available.
    JobProbe.dispatch(&failover).await.unwrap();
    assert_eq!(fallback.size("default").await.unwrap(), 1);
    let _: () = redis::cmd("ACL")
        .arg("SETUSER")
        .arg(&user)
        .arg("on")
        .arg(">fixture-password")
        .arg("~*")
        .arg("+@all")
        .query_async(&mut control)
        .await
        .unwrap();

    JobProbe.dispatch(&failover).await.unwrap();
    assert_eq!(primary.size("default").await.unwrap(), 1);
    let worker = Worker::new(failover.clone()).register::<JobProbe>();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Completed)
    );
    assert_eq!(primary.size("default").await.unwrap(), 0);
    assert_eq!(fallback.size("default").await.unwrap(), 1);
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Completed)
    );
    assert_eq!(primary.reserved_size("default").await.unwrap(), 0);
    assert_eq!(fallback.reserved_size("default").await.unwrap(), 0);
    assert_eq!(worker.work_once_outcome().await.unwrap(), None);
    primary.clear("default").await.unwrap();
    let deleted: usize = redis::cmd("ACL")
        .arg("DELUSER")
        .arg(&user)
        .query_async(&mut control)
        .await
        .unwrap();
    assert_eq!(deleted, 1);
}
