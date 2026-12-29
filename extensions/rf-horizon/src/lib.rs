//! # rf-horizon
//!
//! Laravel Horizon equivalent for Rust - Queue dashboard and advanced queue management.
//!
//! ## Features
//!
//! - **Legacy queue dashboard** - Authorized ready counts and redacted failed-job metadata
//! - **Job Tagging System** - Tag jobs by user, model, or custom attributes for easy filtering
//! - **Queue Balancing** - Auto-balance workers across queues based on workload
//! - **Historical Metrics** - Store snapshots for time-series analysis and graphing
//! - **Worker Monitoring** - Track individual worker processes, CPU, and memory usage
//! - **Supervisor Management** - Manage worker supervisors with scaling and control
//! - **Recent Jobs Store** - Track recently completed and failed jobs
//! - **Job Batching** - Batch jobs with progress tracking
//! - **Job Chaining** - Chain multiple jobs together
//! - **Failed-job operations** - Retry, forget, or flush jobs through the legacy queue backend
//! - **Queue Metrics** - Comprehensive statistics and throughput tracking
//! - **Redis Supervisor** - Run and observe a managed Redis worker pool
//! - **Horizon Facade** - Static access to Horizon functionality
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_horizon::{Horizon, LegacyGate};
//! use rf_jobs::QueueManager;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     // Create queue manager
//!     let queue_manager = QueueManager::new("redis://localhost:6379").await?;
//!
//!     // Create and configure Horizon
//!     let horizon = Horizon::builder()
//!         .queue_manager(queue_manager.clone())
//!         .monitor_queue("default")
//!         .monitor_queue("emails")
//!         .failed_job_retention_days(7)
//!         .build();
//!
//!     // Use a verified identity supplied by an application authentication layer.
//!     struct HorizonOperator;
//!     let gate = LegacyGate::new(|req| req.extensions().get::<HorizonOperator>().is_some());
//!     let _router = rf_horizon::routes_with_gate(
//!         rf_horizon::AppState::new(horizon, queue_manager),
//!         gate,
//!     );
//!     Ok(())
//! }
//! ```

pub mod balancer;
pub mod batching;
pub mod chaining;
pub mod collector;
pub mod dashboard;
pub mod facade;
pub mod failed_jobs;
mod gate;
pub mod metrics;
mod process_job;
pub use process_job::ProcessJob;
pub mod fleet;
pub mod recent_jobs;
pub mod redis_supervisor;
mod runtime_history;
pub use runtime_history::{AttemptOutcome, JobAttempt};
pub mod routes;
pub mod snapshots;
pub mod supervisor;
pub mod tags;
mod telemetry;
pub mod websocket;
pub mod workers;

pub use balancer::{BalanceStrategy, QueueBalancer, QueueInfo};
pub use batching::{Batch, BatchProgress, BatchStatus};
pub use chaining::Chain;
pub use collector::{AggregateStats, MetricsCollector};
pub use dashboard::Dashboard;
pub use facade::{HorizonFacade, HorizonStatus};
pub use failed_jobs::{FailedJob, FailedJobDetails, FailedJobHandler, RetryStrategy};
pub use fleet::{FleetCommand, FleetReplica, SupervisorFleet};
pub use gate::LegacyGate;
pub use metrics::{JobHistoryEntry, JobHistoryStatus, QueueMetrics, WorkerInfo, WorkerStatus};
pub use recent_jobs::{JobStatus, RecentJob, RecentJobsStats, RecentJobsStore};
pub use redis_supervisor::{
    QueueWaitAlert, RedisSupervisor, RedisSupervisorOptions, RedisSupervisorPhase,
    RedisSupervisorSnapshot, WorkerPoolPolicy,
};
pub use routes::{routes, routes_with_gate, AppState};
pub use snapshots::{
    JobMetricsSnapshot, JobTypeMetrics, MetricSnapshot, QueueDataPoint, QueueSnapshot, QueueStats,
    SnapshotStore,
};
pub use supervisor::{Supervisor, SupervisorManager, SupervisorStatus};
pub use tags::{JobTags, TagRegistry, TaggedJob};
pub use websocket::ws_handler;
pub use workers::{CurrentJob, WorkerProcess, WorkerProcessStatus, WorkerRegistry};

use anyhow::Result;
use rf_jobs::QueueManager;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Main Horizon instance for queue monitoring and management
#[derive(Clone)]
pub struct Horizon {
    pub config: Arc<HorizonConfig>,
    state: Arc<RwLock<HorizonState>>,
    collector: Option<MetricsCollector>,
    redis_supervisors: Arc<Vec<RedisSupervisor>>,
}

/// Horizon configuration
#[derive(Debug, Clone)]
pub struct HorizonConfig {
    pub monitored_queues: Vec<String>,
    pub failed_job_retention_days: u32,
    pub metrics_retention_hours: u32,
    pub enable_dashboard: bool,
}

impl Default for HorizonConfig {
    fn default() -> Self {
        Self {
            monitored_queues: vec!["default".to_string()],
            failed_job_retention_days: 7,
            metrics_retention_hours: 48,
            enable_dashboard: true,
        }
    }
}

/// Internal Horizon state
#[derive(Debug, Default, Clone)]
pub struct HorizonState {
    pub batches: HashMap<String, BatchProgress>,
    pub failed_jobs: Vec<FailedJob>,
    pub metrics: HashMap<String, QueueMetrics>,
}

/// Builder for Horizon
pub struct HorizonBuilder {
    config: HorizonConfig,
    queue_manager: Option<QueueManager>,
    redis_supervisors: Vec<RedisSupervisor>,
}

impl HorizonBuilder {
    /// Create a new Horizon builder
    pub fn new() -> Self {
        Self {
            config: HorizonConfig::default(),
            queue_manager: None,
            redis_supervisors: Vec::new(),
        }
    }

    /// Set the queue manager
    pub fn queue_manager(mut self, manager: QueueManager) -> Self {
        self.queue_manager = Some(manager);
        self
    }

    /// Monitor a specific queue
    pub fn monitor_queue(mut self, queue_name: impl Into<String>) -> Self {
        self.config.monitored_queues.push(queue_name.into());
        self
    }

    /// Set failed job retention period
    pub fn failed_job_retention_days(mut self, days: u32) -> Self {
        self.config.failed_job_retention_days = days;
        self
    }

    /// Set metrics retention period
    pub fn metrics_retention_hours(mut self, hours: u32) -> Self {
        self.config.metrics_retention_hours = hours;
        self
    }

    /// Enable or disable dashboard
    pub fn enable_dashboard(mut self, enable: bool) -> Self {
        self.config.enable_dashboard = enable;
        self
    }

    /// Include an actual Redis supervisor in the authorized runtime status API.
    pub fn redis_supervisor(mut self, supervisor: RedisSupervisor) -> Result<Self> {
        if self
            .redis_supervisors
            .iter()
            .any(|existing| existing.name() == supervisor.name())
        {
            anyhow::bail!("A Redis supervisor with this name is already attached");
        }
        self.redis_supervisors.push(supervisor);
        Ok(self)
    }

    /// Build the Horizon instance
    pub fn build(self) -> Horizon {
        let collector = self
            .queue_manager
            .as_ref()
            .map(|qm| MetricsCollector::new(qm.clone(), self.config.monitored_queues.clone()));

        Horizon {
            config: Arc::new(self.config),
            state: Arc::new(RwLock::new(HorizonState::default())),
            collector,
            redis_supervisors: Arc::new(self.redis_supervisors),
        }
    }
}

impl Default for HorizonBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl Horizon {
    /// Create a new Horizon builder
    pub fn builder() -> HorizonBuilder {
        HorizonBuilder::new()
    }

    /// Create a new Horizon instance with default config
    pub fn new() -> Self {
        Self {
            config: Arc::new(HorizonConfig::default()),
            state: Arc::new(RwLock::new(HorizonState::default())),
            collector: None,
            redis_supervisors: Arc::new(Vec::new()),
        }
    }

    /// Starting the standalone legacy dashboard requires a request gate.
    pub async fn serve(self, addr: &str) -> Result<()> {
        dashboard::serve(self, addr).await
    }

    /// Serve the legacy dashboard with an explicit request gate.
    pub async fn serve_with_gate(self, addr: &str, gate: LegacyGate) -> Result<()> {
        dashboard::serve_with_gate(self, addr, gate).await
    }

    /// Starting the legacy queue dashboard requires a request gate.
    pub async fn serve_with_queue_manager(
        self,
        _queue_manager: QueueManager,
        _addr: &str,
    ) -> Result<()> {
        anyhow::bail!("The legacy Horizon dashboard requires an explicit request gate")
    }

    /// Serve the legacy queue dashboard with an explicit request gate.
    pub async fn serve_with_queue_manager_and_gate(
        self,
        queue_manager: QueueManager,
        addr: &str,
        gate: LegacyGate,
    ) -> Result<()> {
        anyhow::ensure!(
            self.config.enable_dashboard,
            "The legacy Horizon dashboard is disabled"
        );
        dashboard::serve_router(
            routes_with_gate(AppState::new(self, queue_manager), gate),
            addr,
        )
        .await
    }

    /// Status snapshots for the attached Redis supervisors.
    pub async fn redis_supervisor_statuses(&self) -> Vec<RedisSupervisorSnapshot> {
        futures::future::join_all(self.redis_supervisors.iter().map(RedisSupervisor::status)).await
    }

    /// Build the read-only runtime status route.
    ///
    /// The gate is invoked on every request. Use the identity established by
    /// trusted application authentication middleware.
    pub fn runtime_routes<F>(&self, authorize: F) -> axum::Router
    where
        F: Fn(&axum::extract::Request) -> bool + Send + Sync + 'static,
    {
        use axum::{
            extract::{Request, State},
            http::StatusCode,
            routing::get,
            Json, Router,
        };
        let authorize = Arc::new(authorize);
        Router::new()
            .route(
                "/horizon/api/runtime/supervisors",
                get(move |State(horizon): State<Horizon>, request: Request| {
                    let allowed = authorize(&request);
                    async move {
                        if !allowed {
                            return Err(StatusCode::FORBIDDEN);
                        }
                        Ok(Json(horizon.redis_supervisor_statuses().await))
                    }
                }),
            )
            .with_state(self.clone())
    }

    /// Supervisor controls requiring a trusted operator gate and write intent.
    pub fn runtime_operator_routes(&self, gate: LegacyGate) -> axum::Router {
        runtime_history::routes(self.clone(), gate)
    }

    /// Get current state snapshot
    pub async fn state(&self) -> HorizonState {
        self.state.read().await.clone()
    }

    /// Record a batch
    pub async fn record_batch(&self, batch_id: String, progress: BatchProgress) {
        let mut state = self.state.write().await;
        state.batches.insert(batch_id, progress);
    }

    /// Record a failed job
    pub async fn record_failed_job(&self, failed_job: FailedJob) {
        let mut state = self.state.write().await;
        state.failed_jobs.push(failed_job);
    }

    /// Update queue metrics
    pub async fn update_metrics(&self, queue_name: String, metrics: QueueMetrics) {
        let mut state = self.state.write().await;
        state.metrics.insert(queue_name, metrics);
    }

    /// Get metrics collector
    pub fn collector(&self) -> Option<&MetricsCollector> {
        self.collector.as_ref()
    }
}

impl Default for Horizon {
    fn default() -> Self {
        Self::new()
    }
}
