#![cfg(feature = "redis-backend")]

use async_trait::async_trait;
use rf_queue::{Job, Jobs, Queue, QueueError, RedisQueue, Worker};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

static HANDLED: Mutex<Option<String>> = Mutex::new(None);

#[derive(Serialize, Deserialize)]
struct PublishReport {
    name: String,
}

#[async_trait]
impl Job for PublishReport {
    async fn handle(&self) -> Result<(), QueueError> {
        *HANDLED.lock().unwrap() = Some(self.name.clone());
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "publish_report"
    }
}

#[tokio::test]
#[ignore = "requires an isolated Redis service via RF_QUEUE_TEST_REDIS_URL"]
async fn named_route_pushes_to_a_redis_worker() {
    let url = std::env::var("RF_QUEUE_TEST_REDIS_URL").expect("Redis test service required");
    let prefix = format!("rustforge-routing-{}", uuid::Uuid::new_v4());
    let queue: Arc<dyn Queue> = Arc::new(RedisQueue::new(&url, &prefix).await.unwrap());
    Jobs::register_connection("redis-reports", queue.clone()).unwrap();
    Jobs::route::<PublishReport>("legacy-reports").unwrap();
    Jobs::forward("legacy-reports", Some("reports"), Some("redis-reports")).unwrap();

    let job_id = Jobs::dispatch(PublishReport {
        name: "weekly".into(),
    })
    .unwrap();
    assert_eq!(queue.size("reports").await.unwrap(), 1);
    assert_eq!(queue.size("legacy-reports").await.unwrap(), 0);
    assert_eq!(queue.size("default").await.unwrap(), 0);

    let worker = Worker::new(Jobs::connection("redis-reports").unwrap())
        .queues(vec!["reports".into()])
        .register::<PublishReport>();
    assert!(worker.work_once().await.unwrap());
    assert_eq!(HANDLED.lock().unwrap().as_deref(), Some("weekly"));
    assert_eq!(queue.size("reports").await.unwrap(), 0);

    let client = redis::Client::open(url.as_str()).unwrap();
    let mut connection = client.get_multiplexed_async_connection().await.unwrap();
    let leftovers: u64 = redis::cmd("EXISTS")
        .arg(format!("{prefix}:job:{job_id}"))
        .arg(format!("{prefix}:processing:reports"))
        .query_async(&mut connection)
        .await
        .unwrap();
    assert_eq!(leftovers, 0, "the worker completed the job in Redis");
}
