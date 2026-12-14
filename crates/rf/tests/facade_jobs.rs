use rf::prelude::*;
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
