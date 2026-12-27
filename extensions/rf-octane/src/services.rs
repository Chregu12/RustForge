use crate::Options;
use anyhow::{bail, ensure, Result};
use rf_cache::{Cache, MemoryCache};
use rf_core::{concurrency::TaskError, Concurrency};
use serde::Serialize;
use std::{
    any::Any,
    collections::HashMap,
    future::Future,
    num::NonZeroUsize,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{watch, Semaphore},
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

/// Typed rows, local to a single server process. A closure updates one row
/// under a lock. No eviction occurs at capacity.
pub struct Table<T> {
    limit: usize,
    rows: Mutex<HashMap<String, T>>,
}
impl<T: Clone> Table<T> {
    pub fn get(&self, key: &str) -> Option<T> {
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }
    pub fn set(&self, key: &str, value: T) -> Result<()> {
        self.update(key, |_| value).map(|_| ())
    }
    pub fn update(&self, key: &str, change: impl FnOnce(Option<&T>) -> T) -> Result<T> {
        ensure!(!key.is_empty() && key.len() <= 512, "invalid table key");
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        ensure!(
            rows.contains_key(key) || rows.len() < self.limit,
            "worker table is full"
        );
        let value = change(rows.get(key));
        rows.insert(key.into(), value.clone());
        Ok(value)
    }
    pub fn delete(&self, key: &str) -> Option<T> {
        self.rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key)
    }
    pub fn snapshot(&self) -> HashMap<String, T> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

type Tables = Arc<Mutex<HashMap<String, Arc<dyn Any + Send + Sync>>>>;

/// Services belong to one pool and survive worker replacement and reloads.
#[derive(Clone)]
pub struct Shared {
    cache: MemoryCache,
    tables: Tables,
    tasks: Arc<Semaphore>,
    task_workers: NonZeroUsize,
    pub(crate) stop: watch::Sender<bool>,
}

impl Shared {
    pub(crate) fn new(config: &Options) -> Self {
        Self {
            cache: MemoryCache::with_capacity(
                NonZeroUsize::new(config.cache_entries).expect("validated cache size"),
            ),
            tables: Default::default(),
            tasks: Arc::new(Semaphore::new(config.task_workers)),
            task_workers: NonZeroUsize::new(config.task_workers)
                .expect("validated task worker count"),
            stop: watch::channel(false).0,
        }
    }
    pub fn cache(&self) -> &MemoryCache {
        &self.cache
    }
    pub fn table<T: Clone + Send + Sync + 'static>(
        &self,
        name: &str,
        capacity: NonZeroUsize,
    ) -> Result<Arc<Table<T>>> {
        ensure!(!name.is_empty() && name.len() <= 128, "invalid table name");
        let mut tables = self.tables.lock().unwrap_or_else(|e| e.into_inner());
        if !tables.contains_key(name) && tables.len() >= 1024 {
            bail!("too many worker tables");
        }
        let table = tables.entry(name.into()).or_insert_with(|| {
            Arc::new(Table::<T> {
                limit: capacity.get(),
                rows: Default::default(),
            })
        });
        let typed = table
            .clone()
            .downcast::<Table<T>>()
            .map_err(|_| anyhow::anyhow!("worker table type mismatch"))?;
        ensure!(
            typed.limit == capacity.get(),
            "worker table capacity mismatch"
        );
        Ok(typed)
    }

    /// Use the same task budget across all simultaneous requests. Preserve
    /// input order while allowing each operation to finish independently.
    pub async fn concurrently<I, F, T>(
        &self,
        tasks: I,
        timeout: Option<Duration>,
    ) -> Vec<Result<T, TaskError>>
    where
        I: IntoIterator<Item = F>,
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        let pool = Concurrency::new(self.task_workers);
        let pool = if let Some(t) = timeout {
            pool.timeout(t)
        } else {
            pool
        };
        let limits = self.tasks.clone();
        let jobs = tasks.into_iter().map(move |job| {
            let limit = limits.clone();
            async move {
                let _guard = limit
                    .acquire_owned()
                    .await
                    .expect("task gate stays open until all references are dropped");
                job.await
            }
        });
        pool.run(jobs).await
    }

    /// Keep the returned handle alive for as long as the interval should run.
    /// Slow executions skip missed ticks and never overlap one another.
    pub fn tick<F, Fut>(&self, period: Duration, immediate: bool, mut run: F) -> Result<Tick>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        ensure!(
            period >= Duration::from_millis(1),
            "tick period must be at least 1 ms"
        );
        let now = Instant::now();
        let next = now
            .checked_add(period)
            .ok_or_else(|| anyhow::anyhow!("tick period overflow"))?;
        let mut stop = self.stop.subscribe();
        let task = tokio::spawn(async move {
            let mut timer = tokio::time::interval_at(if immediate { now } else { next }, period);
            timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _=async { let _=stop.wait_for(|stopped|*stopped).await; }=>break,
                    _=timer.tick()=>run().await,
                }
            }
        });
        Ok(Tick(Some(task)))
    }

    /// Refresh immediately and then at the supplied interval. A failed
    /// refresh preserves the cached value until its original TTL expires.
    pub fn cache_interval<F, Fut, T>(
        &self,
        key: String,
        period: Duration,
        ttl: Duration,
        mut run: F,
    ) -> Result<Tick>
    where
        F: FnMut() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
        T: Serialize + Send + Sync + 'static,
    {
        ensure!(
            !key.is_empty() && ttl >= period && Instant::now().checked_add(ttl).is_some(),
            "invalid cache interval key or TTL"
        );
        let cache = self.cache.clone();
        self.tick(period, true, move || {
            let cache = cache.clone();
            let key = key.clone();
            let task = run();
            async move {
                if let Ok(value) = task.await {
                    let _ = cache.set(&key, &value, ttl).await;
                }
            }
        })
    }
}

#[must_use = "dropping the tick handle cancels the interval"]
pub struct Tick(Option<JoinHandle<()>>);
impl Tick {
    pub fn is_finished(&self) -> bool {
        self.0.as_ref().is_none_or(JoinHandle::is_finished)
    }
    pub async fn cancel(mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
            let _ = handle.await;
        }
    }
}
impl Drop for Tick {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}
