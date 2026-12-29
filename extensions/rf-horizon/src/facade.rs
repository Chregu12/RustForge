//! Horizon facade for easy access to core functionality
//!
//! This facade provides a synchronous public API that wraps async functionality internally.

use anyhow::Result;
use rf_core::runtime::block_on;
use std::sync::Arc;
use tokio::sync::RwLock;

use crate::{
    metrics::QueueMetrics,
    recent_jobs::{RecentJobsStats, RecentJobsStore},
    snapshots::SnapshotStore,
    supervisor::{Supervisor, SupervisorManager},
    tags::TagRegistry,
    workers::WorkerRegistry,
    MetricsCollector, RedisSupervisor,
};

/// Horizon status
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HorizonStatus {
    pub is_paused: bool,
    pub total_supervisors: usize,
    pub running_supervisors: usize,
    pub total_workers: usize,
    pub active_workers: usize,
    pub recent_jobs: usize,
    pub total_processed: u64,
    pub total_failed: u64,
}

/// Global Horizon facade instance
static HORIZON_INSTANCE: once_cell::sync::Lazy<Arc<RwLock<Option<HorizonFacadeInstance>>>> =
    once_cell::sync::Lazy::new(|| Arc::new(RwLock::new(None)));

/// Internal Horizon facade instance
struct HorizonFacadeInstance {
    supervisor_manager: SupervisorManager,
    worker_registry: WorkerRegistry,
    tag_registry: TagRegistry,
    snapshot_store: SnapshotStore,
    recent_jobs_store: RecentJobsStore,
    paused: bool,
    metrics_source: Option<MetricsSource>,
}

#[derive(Clone)]
enum MetricsSource {
    Collector(MetricsCollector),
    Redis(RedisSupervisor),
}

impl MetricsSource {
    async fn read(&self) -> Result<std::collections::HashMap<String, QueueMetrics>> {
        match self {
            Self::Collector(collector) => {
                collector.collect().await?;
                Ok(collector.get_metrics().await)
            }
            Self::Redis(supervisor) => supervisor.queue_metrics().await,
        }
    }
}

impl HorizonFacadeInstance {
    fn new() -> Self {
        let worker_registry = WorkerRegistry::new();
        let supervisor_manager = SupervisorManager::new(worker_registry.clone());

        Self {
            supervisor_manager,
            worker_registry,
            tag_registry: TagRegistry::new(),
            snapshot_store: SnapshotStore::with_default_capacity(),
            recent_jobs_store: RecentJobsStore::with_default_capacity(),
            paused: false,
            metrics_source: None,
        }
    }
}

/// Horizon facade for static access
pub struct HorizonFacade;

impl HorizonFacade {
    /// Initialize the Horizon facade
    pub fn init() {
        block_on(async {
            let mut instance = HORIZON_INSTANCE.write().await;
            if instance.is_none() {
                *instance = Some(HorizonFacadeInstance::new());
            }
        })
    }

    /// Ensure instance is initialized (internal async helper)
    async fn ensure_init_async() {
        let instance = HORIZON_INSTANCE.read().await;
        if instance.is_none() {
            drop(instance);
            let mut instance = HORIZON_INSTANCE.write().await;
            if instance.is_none() {
                *instance = Some(HorizonFacadeInstance::new());
            }
        }
    }

    /// Pause all queues
    pub fn pause() -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let mut instance = HORIZON_INSTANCE.write().await;

            if let Some(ref mut horizon) = *instance {
                horizon.paused = true;
                horizon.supervisor_manager.pause_all().await?;
                horizon.worker_registry.pause_all().await;
            }

            Ok(())
        })
    }

    /// Resume all queues
    pub fn continue_() -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let mut instance = HORIZON_INSTANCE.write().await;

            if let Some(ref mut horizon) = *instance {
                horizon.paused = false;
                horizon.supervisor_manager.continue_all().await?;
                horizon.worker_registry.resume_all().await;
            }

            Ok(())
        })
    }

    /// Get current status
    pub fn status() -> HorizonStatus {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                let total_supervisors = horizon.supervisor_manager.count().await;
                let running_supervisors = horizon.supervisor_manager.running().await.len();
                let total_workers = horizon.worker_registry.count().await;
                let active_workers = horizon.worker_registry.active().await.len();
                let recent_jobs = horizon.recent_jobs_store.count().await;
                let total_processed = horizon.worker_registry.total_jobs_processed().await;
                let total_failed = horizon.worker_registry.total_jobs_failed().await;

                HorizonStatus {
                    is_paused: horizon.paused,
                    total_supervisors,
                    running_supervisors,
                    total_workers,
                    active_workers,
                    recent_jobs,
                    total_processed,
                    total_failed,
                }
            } else {
                HorizonStatus {
                    is_paused: false,
                    total_supervisors: 0,
                    running_supervisors: 0,
                    total_workers: 0,
                    active_workers: 0,
                    recent_jobs: 0,
                    total_processed: 0,
                    total_failed: 0,
                }
            }
        })
    }

    /// Check if paused
    pub fn is_paused() -> bool {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.paused
            } else {
                false
            }
        })
    }

    /// Read metrics from the application's legacy collector.
    pub fn use_metrics_collector(collector: MetricsCollector) {
        Self::set_metrics_source(MetricsSource::Collector(collector));
    }

    /// Read metrics for an explicitly selected Redis supervisor.
    pub fn use_redis_supervisor(supervisor: RedisSupervisor) {
        Self::set_metrics_source(MetricsSource::Redis(supervisor));
    }

    fn set_metrics_source(source: MetricsSource) {
        block_on(async {
            let mut instance = HORIZON_INSTANCE.write().await;
            instance
                .get_or_insert_with(HorizonFacadeInstance::new)
                .metrics_source = Some(source);
        });
    }

    /// Get metrics for a configured queue. Use [Self::try_queue_metrics] to
    /// distinguish backend failures from missing queues.
    pub fn queue_metrics(queue: &str) -> Option<QueueMetrics> {
        Self::try_queue_metrics(queue).ok().flatten()
    }

    /// Get live queue metrics and propagate backend errors.
    pub fn try_queue_metrics(queue: &str) -> Result<Option<QueueMetrics>> {
        block_on(async {
            let source = HORIZON_INSTANCE
                .read()
                .await
                .as_ref()
                .and_then(|instance| instance.metrics_source.clone());
            match source {
                Some(source) => Ok(source.read().await?.remove(queue)),
                None => Ok(None),
            }
        })
    }

    /// Sample the attached source into the facade's bounded snapshot store.
    pub fn capture_metrics_snapshot() -> Result<()> {
        block_on(async {
            let (source, store) = HORIZON_INSTANCE
                .read()
                .await
                .as_ref()
                .and_then(|instance| {
                    Some((
                        instance.metrics_source.clone()?,
                        instance.snapshot_store.clone(),
                    ))
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("Horizon facade metrics source is not configured")
                })?;
            store.take_snapshot(&source.read().await?).await;
            Ok(())
        })
    }

    /// Get all supervisors
    pub fn supervisors() -> Vec<Supervisor> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.supervisor_manager.all().await
            } else {
                Vec::new()
            }
        })
    }

    /// Add a supervisor
    pub fn add_supervisor(supervisor: Supervisor) -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.supervisor_manager.add(supervisor).await;
            }

            Ok(())
        })
    }

    /// Start a supervisor
    pub fn start_supervisor(name: &str) -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.supervisor_manager.start(name).await?;
            }

            Ok(())
        })
    }

    /// Pause a supervisor
    pub fn pause_supervisor(name: &str) -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.supervisor_manager.pause(name).await?;
            }

            Ok(())
        })
    }

    /// Scale a supervisor
    pub fn scale_supervisor(name: &str, count: u32) -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.supervisor_manager.scale(name, count).await?;
            }

            Ok(())
        })
    }

    /// Get worker registry
    pub fn worker_registry() -> WorkerRegistry {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.worker_registry.clone()
            } else {
                WorkerRegistry::new()
            }
        })
    }

    /// Get tag registry
    pub fn tag_registry() -> TagRegistry {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.tag_registry.clone()
            } else {
                TagRegistry::new()
            }
        })
    }

    /// Get snapshot store
    pub fn snapshot_store() -> SnapshotStore {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.snapshot_store.clone()
            } else {
                SnapshotStore::with_default_capacity()
            }
        })
    }

    /// Get recent jobs store
    pub fn recent_jobs_store() -> RecentJobsStore {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.recent_jobs_store.clone()
            } else {
                RecentJobsStore::with_default_capacity()
            }
        })
    }

    /// Get recent jobs statistics
    pub fn recent_jobs_stats() -> RecentJobsStats {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.recent_jobs_store.stats().await
            } else {
                RecentJobsStats {
                    total: 0,
                    pending: 0,
                    completed: 0,
                    failed: 0,
                    avg_runtime: 0.0,
                    success_rate: 1.0,
                }
            }
        })
    }

    /// Clear all metrics (for testing)
    pub fn clear_metrics() -> Result<()> {
        block_on(async {
            Self::ensure_init_async().await;
            let instance = HORIZON_INSTANCE.read().await;

            if let Some(ref horizon) = *instance {
                horizon.snapshot_store.clear().await;
                horizon.recent_jobs_store.clear().await;
            }

            Ok(())
        })
    }

    /// Reset the facade (for testing)
    pub fn reset() {
        block_on(async {
            let mut instance = HORIZON_INSTANCE.write().await;
            *instance = None;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // These tests intentionally reset the process-wide facade. Keep each
    // reset, operation and observation together while other tests run in parallel.
    fn fresh_facade() -> std::sync::MutexGuard<'static, ()> {
        static GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = GUARD
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        HorizonFacade::reset();
        HorizonFacade::init();
        guard
    }

    #[test]
    fn test_horizon_facade_init() {
        let _guard = fresh_facade();
        let status = HorizonFacade::status();
        assert_eq!(status.total_supervisors, 0);
        assert!(!status.is_paused);
    }

    #[test]
    fn test_horizon_facade_pause_continue() {
        let _guard = fresh_facade();

        HorizonFacade::pause().unwrap();
        assert!(HorizonFacade::is_paused());

        HorizonFacade::continue_().unwrap();
        assert!(!HorizonFacade::is_paused());
    }

    #[test]
    fn test_horizon_facade_add_supervisor() {
        let _guard = fresh_facade();

        let supervisor = Supervisor::new("test-supervisor", "default");
        HorizonFacade::add_supervisor(supervisor).unwrap();

        let status = HorizonFacade::status();
        assert_eq!(status.total_supervisors, 1);
    }

    #[test]
    fn test_horizon_facade_supervisors() {
        let _guard = fresh_facade();

        let supervisor = Supervisor::new("test-supervisor", "default");
        HorizonFacade::add_supervisor(supervisor).unwrap();

        let supervisors = HorizonFacade::supervisors();
        assert_eq!(supervisors.len(), 1);
        assert_eq!(supervisors[0].name, "test-supervisor");
    }

    #[test]
    fn test_horizon_facade_worker_registry() {
        let _guard = fresh_facade();

        let registry = HorizonFacade::worker_registry();
        block_on(async {
            assert_eq!(registry.count().await, 0);
        });
    }

    #[test]
    fn test_horizon_facade_recent_jobs_stats() {
        let _guard = fresh_facade();

        let stats = HorizonFacade::recent_jobs_stats();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.success_rate, 1.0);
    }

    #[test]
    fn test_horizon_facade_clear_metrics() {
        let _guard = fresh_facade();

        HorizonFacade::clear_metrics().unwrap();

        let stats = HorizonFacade::recent_jobs_stats();
        assert_eq!(stats.total, 0);
    }
}
