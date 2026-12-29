//! Batch relationship loading with a typed registry and bounded concurrency.
//!
//! Register named relations through `loaders_mut`. Choose `load_query` for
//! a filtered SeaORM query or `load_into` for rows you already hold. Only the
//! independent root paths in `with_parallel` run concurrently. Paths with
//! shared prefixes are coalesced before any queries run.
//!
//! `queries_executed` counts base queries and invocations of a relationship
//! loader. A custom loader can perform additional queries internally.
//! `parallel_tasks` counts scheduled relation futures. The memory and
//! allocation fields are reserved for external instrumentation.

use dashmap::DashMap;
use sea_orm::{DatabaseConnection, DbErr, EntityTrait, ModelTrait, Select};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;

use crate::eager_loading::{
    Counts, EagerLoadError, EagerLoadRelation, EagerLoadable, EagerLoader, LoadOptions,
};

/// Optimized eager loading errors
#[derive(Error, Debug)]
pub enum OptimizedEagerLoadError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] DbErr),

    #[error("Eager load error: {0}")]
    EagerLoadError(#[from] EagerLoadError),

    #[error("Parallel execution error: {0}")]
    ParallelError(String),

    #[error("Invalid batch size: {0}")]
    InvalidBatchSize(usize),
}

pub type OptimizedResult<T> = Result<T, OptimizedEagerLoadError>;

/// Configuration for optimized eager loading
#[derive(Debug, Clone)]
pub struct OptimizationConfig {
    /// Enable parallel loading for independent relations
    pub enable_parallel: bool,

    /// Batch size for chunked loading (0 = no batching)
    pub batch_size: usize,

    /// Enable query consolidation (combine similar queries)
    pub enable_query_consolidation: bool,

    /// Preallocate capacity for result vectors
    pub preallocate_capacity: bool,

    /// Maximum parallelism level
    pub max_parallel_tasks: usize,
}

impl Default for OptimizationConfig {
    fn default() -> Self {
        Self {
            enable_parallel: true,
            batch_size: 1000,
            enable_query_consolidation: true,
            preallocate_capacity: true,
            max_parallel_tasks: 10,
        }
    }
}

/// Performance metrics for eager loading
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EagerLoadMetrics {
    /// Total relations loaded
    pub relations_loaded: usize,

    /// Total models loaded
    pub models_loaded: usize,

    /// Number of database queries executed
    pub queries_executed: usize,

    /// Time spent loading relations (milliseconds)
    pub load_time_ms: u64,

    /// Number of parallel tasks spawned
    pub parallel_tasks: usize,

    /// Number of allocations avoided
    pub allocations_saved: usize,

    /// Memory used (bytes)
    pub memory_used: usize,
}

impl EagerLoadMetrics {
    /// Calculate average load time per relation
    pub fn avg_load_time_ms(&self) -> f64 {
        if self.relations_loaded == 0 {
            return 0.0;
        }
        self.load_time_ms as f64 / self.relations_loaded as f64
    }

    /// Calculate queries per relation (should be ~1.0 for optimal)
    pub fn queries_per_relation(&self) -> f64 {
        if self.relations_loaded == 0 {
            return 0.0;
        }
        self.queries_executed as f64 / self.relations_loaded as f64
    }

    /// Calculate improvement over N+1
    /// Returns how many times faster than N+1 approach
    pub fn n_plus_1_improvement(&self, model_count: usize) -> f64 {
        if self.queries_executed == 0 {
            return 0.0;
        }

        // N+1 would execute: 1 + (N * relations_loaded) queries
        let n_plus_1_queries = 1 + (model_count * self.relations_loaded);

        n_plus_1_queries as f64 / self.queries_executed as f64
    }
}

/// Optimized eager loader with advanced performance features
pub struct OptimizedEagerLoader<'a> {
    loader: EagerLoader,
    connection: std::marker::PhantomData<&'a DatabaseConnection>,
    config: OptimizationConfig,
    relations: Vec<String>,
    parallel_relations: Vec<String>,
    metrics: Arc<parking_lot::RwLock<EagerLoadMetrics>>,
}

impl<'a> OptimizedEagerLoader<'a> {
    /// Create a new optimized eager loader
    pub fn new(db: &'a DatabaseConnection) -> Self {
        Self {
            loader: EagerLoader::new(db.clone()),
            connection: std::marker::PhantomData,
            config: OptimizationConfig::default(),
            relations: Vec::new(),
            parallel_relations: Vec::new(),
            metrics: Arc::new(parking_lot::RwLock::new(EagerLoadMetrics::default())),
        }
    }

    /// Add a relation to load
    pub fn with(mut self, relation: &str) -> Self {
        self.relations.push(relation.to_string());
        self
    }

    /// Add multiple relations to load
    pub fn with_all(mut self, relations: &[&str]) -> Self {
        for relation in relations {
            self.relations.push(relation.to_string());
        }
        self
    }

    /// Add relations to load in parallel
    pub fn with_parallel(mut self, relations: &[&str]) -> Self {
        for relation in relations {
            self.parallel_relations.push(relation.to_string());
        }
        self
    }

    /// Add nested relation (e.g., "posts.comments")
    pub fn with_nested(mut self, path: &str) -> Self {
        self.relations.push(path.to_string());
        self
    }

    /// Set batch size for chunked loading
    pub fn batch_size(mut self, size: usize) -> Self {
        self.config.batch_size = size;
        self
    }

    /// Enable query consolidation
    pub fn enable_query_consolidation(mut self) -> Self {
        self.config.enable_query_consolidation = true;
        self
    }

    /// Disable parallel loading
    pub fn disable_parallel(mut self) -> Self {
        self.config.enable_parallel = false;
        self
    }

    /// Set maximum parallel tasks
    pub fn max_parallel_tasks(mut self, max: usize) -> Self {
        self.config.max_parallel_tasks = max;
        self
    }

    /// Register the relationship handlers used by this loader.
    pub fn loaders_mut(&mut self) -> &mut EagerLoader {
        &mut self.loader
    }

    fn requested(&self) -> Vec<EagerLoadRelation> {
        self.relations
            .iter()
            .chain(&self.parallel_relations)
            .map(|path| EagerLoadRelation::from_path(path))
            .collect()
    }

    fn options(&self) -> LoadOptions<'_> {
        LoadOptions {
            batch_size: self.config.batch_size,
            concurrency: if self.config.enable_parallel {
                self.config.max_parallel_tasks
            } else {
                1
            },
            parallel: &self.parallel_relations,
        }
    }

    fn record(&self, counts: Counts, started: Instant) {
        let mut metrics = self.metrics.write();
        metrics.relations_loaded += counts.relations;
        metrics.models_loaded += counts.rows;
        metrics.queries_executed += counts.batches;
        metrics.parallel_tasks += counts.parallel;
        metrics.load_time_ms += started.elapsed().as_millis() as u64;
    }

    /// Read all rows of a SeaORM model and its registered relationships.
    /// For tenant, policy or pagination filters, use `load_query` instead.
    pub async fn load<M>(&self) -> OptimizedResult<Vec<M>>
    where
        M: ModelTrait + EagerLoadable,
        M::Entity: EntityTrait<Model = M>,
    {
        self.load_query(M::Entity::find()).await
    }

    /// Apply the caller's query, with membership and ordering intact.
    pub async fn load_query<E: EntityTrait>(
        &self,
        query: Select<E>,
    ) -> OptimizedResult<Vec<E::Model>>
    where
        E::Model: EagerLoadable + Sync,
    {
        let started = Instant::now();
        let (models, counts) = self
            .loader
            .query_with(query, &self.requested(), self.options())
            .await?;
        self.record(counts, started);
        Ok(models)
    }

    /// Load relations for existing models. No base table query is issued.
    pub async fn load_into<M: EagerLoadable + 'static>(
        &self,
        models: &mut [M],
    ) -> OptimizedResult<()> {
        let started = Instant::now();
        let counts = self
            .loader
            .load_with(models, &self.requested(), self.options())
            .await?;
        self.record(counts, started);
        Ok(())
    }

    /// Get performance metrics
    pub fn metrics(&self) -> EagerLoadMetrics {
        self.metrics.read().clone()
    }

    /// Reset performance metrics
    pub fn reset_metrics(&self) {
        *self.metrics.write() = EagerLoadMetrics::default();
    }
}

/// Memory pool for temporary buffers (reduces allocations)
pub struct BufferPool {
    pools: DashMap<usize, Vec<Vec<u8>>>,
    max_pool_size: usize,
}

impl BufferPool {
    /// Create a new buffer pool
    pub fn new(max_pool_size: usize) -> Self {
        Self {
            pools: DashMap::new(),
            max_pool_size,
        }
    }

    /// Get a buffer with the specified capacity
    pub fn get(&self, capacity: usize) -> Vec<u8> {
        if let Some(mut pool) = self.pools.get_mut(&capacity) {
            if let Some(buffer) = pool.pop() {
                return buffer;
            }
        }

        Vec::with_capacity(capacity)
    }

    /// Return a buffer to the pool
    pub fn put(&self, mut buffer: Vec<u8>) {
        let capacity = buffer.capacity();

        // Clear buffer but keep capacity
        buffer.clear();

        let mut pool = self.pools.entry(capacity).or_default();

        if pool.len() < self.max_pool_size {
            pool.push(buffer);
        }
    }

    /// Clear all pools
    pub fn clear(&self) {
        self.pools.clear();
    }
}

impl Default for BufferPool {
    fn default() -> Self {
        Self::new(100)
    }
}

type QueryGroups = HashMap<String, Vec<String>>;

/// Hold the snapshot across await points without holding the queue lock.
/// Cancellation has the same retry semantics as a failed read.
struct PendingReads<'a> {
    queue: &'a parking_lot::Mutex<QueryGroups>,
    remaining: Vec<(String, Vec<String>)>,
}

impl Drop for PendingReads<'_> {
    fn drop(&mut self) {
        if self.remaining.is_empty() {
            return;
        }
        let mut queue = self.queue.lock();
        for (table, mut ids) in self.remaining.drain(..) {
            let newer = queue.entry(table).or_default();
            ids.append(newer);
            *newer = ids;
        }
    }
}

/// Groups pending reads by table and deduplicates matching IDs.
pub struct QueryConsolidator {
    pending_queries: Arc<parking_lot::Mutex<QueryGroups>>,
}

impl QueryConsolidator {
    /// Create a new query consolidator
    pub fn new() -> Self {
        Self {
            pending_queries: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }

    /// Add a query to be consolidated
    pub fn add_query(&self, table: String, id: String) {
        let mut pending = self.pending_queries.lock();
        pending.entry(table).or_default().push(id);
    }

    /// Execute one read per table. Newer requests stay queued for the next
    /// flush. A failed or cancelled read and any unstarted reads are restored.
    /// Use idempotent executors because interrupted reads can run again.
    pub async fn flush<F, Fut>(&self, executor: F) -> OptimizedResult<()>
    where
        F: Fn(String, Vec<String>) -> Fut,
        Fut: std::future::Future<Output = Result<(), DbErr>>,
    {
        let snapshot = std::mem::take(&mut *self.pending_queries.lock());
        let mut reads = PendingReads {
            queue: &self.pending_queries,
            remaining: snapshot.into_iter().collect(),
        };
        while let Some((table, ids)) = reads.remaining.last() {
            let mut seen = HashSet::new();
            let unique = ids
                .iter()
                .filter(|id| seen.insert(id.as_str()))
                .cloned()
                .collect();
            executor(table.clone(), unique).await?;
            reads.remaining.pop();
        }

        Ok(())
    }
}

impl Default for QueryConsolidator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_optimization_config_default() {
        let config = OptimizationConfig::default();
        assert!(config.enable_parallel);
        assert_eq!(config.batch_size, 1000);
        assert!(config.enable_query_consolidation);
    }

    #[test]
    fn test_eager_load_metrics() {
        let metrics = EagerLoadMetrics {
            relations_loaded: 3,
            models_loaded: 100,
            queries_executed: 4, // 1 base + 3 relations
            load_time_ms: 150,
            ..Default::default()
        };

        assert_eq!(metrics.avg_load_time_ms(), 50.0);
        assert_eq!(metrics.queries_per_relation(), 4.0 / 3.0);

        // N+1 would be: 1 + (100 * 3) = 301 queries
        // We only did 4 queries
        // Improvement: 301 / 4 = 75.25x faster
        let improvement = metrics.n_plus_1_improvement(100);
        assert!(improvement > 70.0);
    }

    #[test]
    fn test_buffer_pool() {
        let pool = BufferPool::new(10);

        // Get a buffer
        let mut buffer = pool.get(1024);
        assert!(buffer.capacity() >= 1024);

        // Use it
        buffer.extend_from_slice(b"test data");

        // Return to pool
        pool.put(buffer);

        // Get it back (should be reused)
        let buffer2 = pool.get(1024);
        assert_eq!(buffer2.len(), 0); // Should be cleared
        assert!(buffer2.capacity() >= 1024);
    }

    #[test]
    fn test_query_consolidator() {
        let consolidator = QueryConsolidator::new();

        consolidator.add_query("users".to_string(), "1".to_string());
        consolidator.add_query("users".to_string(), "2".to_string());
        consolidator.add_query("posts".to_string(), "10".to_string());

        let pending = consolidator.pending_queries.lock();
        assert_eq!(pending.get("users").unwrap().len(), 2);
        assert_eq!(pending.get("posts").unwrap().len(), 1);
    }

    #[tokio::test]
    async fn query_failure_restores_only_unfinished_tables_before_newer_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let pending = QueryConsolidator::new();
        for table in ["people", "addresses", "posts"] {
            pending.add_query(table.into(), "1".into());
            pending.add_query(table.into(), "1".into());
        }
        let calls = AtomicUsize::new(0);
        let result = pending
            .flush(|table, ids| {
                assert_eq!(ids, ["1"]);
                std::future::ready(if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(())
                } else {
                    pending.add_query(table, "2".into());
                    Err(DbErr::Custom("read interrupted".into()))
                })
            })
            .await;
        assert!(result.is_err());
        let mut remaining: Vec<_> = pending.pending_queries.lock().values().cloned().collect();
        remaining.sort();
        assert_eq!(remaining, [vec!["1", "1"], vec!["1", "1", "2"]]);
        pending
            .flush(|_, ids| {
                assert!(ids == ["1"] || ids == ["1", "2"]);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        assert!(pending.pending_queries.lock().is_empty());
    }

    #[tokio::test]
    async fn cancellation_restores_the_in_flight_query() {
        let pending = QueryConsolidator::new();
        pending.add_query("people".into(), "one".into());
        {
            let read = pending.flush(|_, _| std::future::pending());
            tokio::pin!(read);
            assert!(futures::poll!(read).is_pending());
            pending.add_query("people".into(), "two".into());
        }
        assert_eq!(pending.pending_queries.lock()["people"], ["one", "two"]);
    }
}
