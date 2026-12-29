use rf::prelude::*;
use rf_queue::{JobHandler, QueueError};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

static COUNT: AtomicUsize = AtomicUsize::new(0);

#[derive(serde::Serialize, serde::Deserialize, QueueJob)]
#[serde(crate = "serde")]
struct Count(usize);

#[rf_queue::async_trait::async_trait]
impl JobHandler for Count {
    async fn handle(&self) -> Result<(), QueueError> {
        COUNT.fetch_add(self.0, Ordering::SeqCst);
        Ok(())
    }
}

#[auto_await]
async fn submit() -> AppResult<()> {
    let first = Jobs::dispatch(Count(2))?;
    let second = Jobs::dispatch(Count(3)).await?;
    let later = Jobs::dispatch_later(Count(100), Duration::from_secs(300))?;
    assert_ne!(first, second);
    assert_ne!(first, later);
    Ok(())
}

#[tokio::test]
async fn implicit_and_explicit_dispatch_use_the_same_worker() {
    Jobs::set_queue(Arc::new(MemoryQueue::new()));
    submit().await.unwrap();
    assert_eq!(COUNT.load(Ordering::SeqCst), 0);
    let worker = Worker::new(Jobs::queue()).register::<Count>();
    assert!(worker.work_once().await.unwrap());
    assert!(worker.work_once().await.unwrap());
    assert!(!worker.work_once().await.unwrap());
    assert_eq!(COUNT.load(Ordering::SeqCst), 5);

    let named: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::register_connection("fixture-workers", named.clone()).unwrap();
    Jobs::route_to::<Count>("routed", "fixture-workers").unwrap();
    Jobs::dispatch(Count(7)).await.unwrap();
    Jobs::dispatch_on(Count(8), "fixture-workers", "explicit")
        .await
        .unwrap();
    QueueJobs::dispatch(Count(9)).unwrap();
    assert_eq!(
        Jobs::connection("fixture-workers")
            .unwrap()
            .pending_size("routed")
            .await
            .unwrap(),
        2
    );
    assert_eq!(named.pending_size("explicit").await.unwrap(), 1);

    let fake = Jobs::fake();
    fake.scope(async {
        Jobs::dispatch(Count(1000)).await.unwrap();
    })
    .await;
    assert_eq!(fake.pushed::<Count>().len(), 1);
    assert_eq!(named.pending_size("routed").await.unwrap(), 2);
}

#[cfg(feature = "redis-cache")]
#[auto_await]
async fn read_shared_cache(url: &str) -> Result<Option<u32>, CacheError> {
    let cache = Cache::redis(url, "rf-test")?;
    cache.set("count", &42u32, Duration::from_secs(30))?;
    let explicit = cache.get::<u32>("count").await?;
    let implicit = cache.get::<u32>("count")?;
    assert_eq!(explicit, implicit);
    Ok(implicit)
}

#[cfg(feature = "redis-cache")]
#[tokio::test]
async fn redis_configuration_errors_remain_errors() {
    assert!(read_shared_cache("invalid://").await.is_err());
}
