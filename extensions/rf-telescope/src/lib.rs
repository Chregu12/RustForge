//! **EXPERIMENTAL — not part of the RustForge 1.0 supported surface; API may change without a SemVer bump.**
//!
//! # rf-telescope
//!
//! Laravel Telescope equivalent for Rust - Debugging dashboard for request/query monitoring.
//!
//! ## Features
//!
//! - Request monitoring with detailed information
//! - Database query logging and analysis
//! - Exception tracking with stack traces
//! - Job monitoring
//! - Email preview
//! - Web dashboard
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_telescope::Telescope;
//!
//! #[tokio::main]
//! async fn main() -> anyhow::Result<()> {
//!     let telescope = Telescope::new()
//!         .watch_requests()
//!         .watch_queries()
//!         .watch_exceptions()
//!         .enabled_in_production(false);
//!
//!     // Use as middleware
//!     // app.layer(telescope.middleware());
//!
//!     Ok(())
//! }
//! ```

pub mod dashboard;
pub mod middleware;
#[cfg(feature = "distributed-pulse")]
pub mod pulse;
pub mod storage;
pub mod watchers;

pub use dashboard::Dashboard;
pub use middleware::telescope_layer;
pub use storage::{Entry, EntryType, Storage};
#[cfg(feature = "runtime-watchers")]
pub use watchers::runtime::{LogWatcher, RuntimeSink, RuntimeWriter};
pub use watchers::{
    cache::CacheWatcher,
    exception::ExceptionWatcher,
    job::JobWatcher,
    mail::MailWatcher,
    operations::{ObservedOperation, ObservedOutcome},
    query::QueryWatcher,
    request::RequestWatcher,
};

use anyhow::Result;
use std::sync::Arc;

/// Main Telescope instance for application monitoring
#[derive(Clone)]
pub struct Telescope {
    config: Arc<TelescopeConfig>,
    storage: Storage,
    #[cfg(feature = "distributed-pulse")]
    pulse: Option<pulse::Pulse>,
}

/// Telescope configuration
#[derive(Debug, Clone)]
pub struct TelescopeConfig {
    pub enabled: bool,
    pub watch_requests: bool,
    pub watch_queries: bool,
    pub watch_exceptions: bool,
    pub watch_jobs: bool,
    pub watch_mail: bool,
    pub enabled_in_production: bool,
    pub retention_hours: u32,
}

impl Default for TelescopeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            watch_requests: false,
            watch_queries: false,
            watch_exceptions: false,
            watch_jobs: false,
            watch_mail: false,
            enabled_in_production: false,
            retention_hours: 24,
        }
    }
}

impl Telescope {
    /// Create a new Telescope instance
    pub fn new() -> Self {
        let config = TelescopeConfig::default();
        let mut storage = Storage::new();
        storage.set_retention(config.retention_hours);
        Self {
            config: Arc::new(config),
            storage,
            #[cfg(feature = "distributed-pulse")]
            pulse: None,
        }
    }

    /// Use file-backed telemetry with the configured retention window.
    pub async fn with_sqlite(mut self, path: impl AsRef<std::path::Path>) -> Result<Self> {
        self.storage = Storage::sqlite(path, self.config.retention_hours).await?;
        #[cfg(feature = "distributed-pulse")]
        self.storage.set_pulse(self.pulse.clone());
        Ok(self)
    }

    /// Mirror measured requests into the shared Pulse database.
    #[cfg(feature = "distributed-pulse")]
    pub fn with_distributed_pulse(mut self, pulse: pulse::Pulse) -> Self {
        self.storage.set_pulse(Some(pulse.clone()));
        self.pulse = Some(pulse);
        self
    }

    /// Enable request watching
    pub fn watch_requests(mut self) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.watch_requests = true;
        self
    }

    /// Enable query watching
    pub fn watch_queries(mut self) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.watch_queries = true;
        self
    }

    /// Enable exception watching
    pub fn watch_exceptions(mut self) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.watch_exceptions = true;
        self
    }

    /// Enable job watching
    pub fn watch_jobs(mut self) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.watch_jobs = true;
        self
    }

    /// Enable mail watching
    pub fn watch_mail(mut self) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.watch_mail = true;
        self
    }

    /// Set whether Telescope is enabled in production
    pub fn enabled_in_production(mut self, enabled: bool) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.enabled_in_production = enabled;
        self
    }

    /// Set data retention period in hours
    pub fn retention_hours(mut self, hours: u32) -> Self {
        let config = Arc::make_mut(&mut self.config);
        config.retention_hours = hours;
        self.storage.set_retention(hours);
        self
    }

    /// Prune old data even during quiet periods. The shutdown signal stops
    /// scheduling new pruning operations.
    pub async fn run_retention_until(
        &self,
        interval: std::time::Duration,
        shutdown: impl std::future::Future<Output = ()>,
    ) -> Result<()> {
        anyhow::ensure!(
            !interval.is_zero(),
            "Telescope retention interval must be positive"
        );
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tokio::pin!(shutdown);
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                _ = timer.tick() => {
                    self.storage.try_prune(i64::from(self.config.retention_hours)).await?;
                    #[cfg(feature = "distributed-pulse")]
                    if let Some(pulse) = &self.pulse {
                        pulse.prune_configured().await?;
                    }
                }
            }
        }
    }

    /// Get the storage instance
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Start the Telescope dashboard server
    pub async fn serve(self, addr: &str) -> Result<()> {
        dashboard::serve(self, addr).await
    }

    /// Check if Telescope is enabled
    pub fn is_enabled(&self) -> bool {
        let production = ["APP_ENV", "RUST_ENV"].iter().any(|key| {
            std::env::var(key).is_ok_and(|value| {
                let value = value.trim();
                value.eq_ignore_ascii_case("production") || value.eq_ignore_ascii_case("prod")
            })
        });
        self.config.enabled && (!production || self.config.enabled_in_production)
    }

    /// Create middleware for Axum
    pub fn middleware(&self) -> TelescopeMiddleware {
        TelescopeMiddleware {
            telescope: self.clone(),
        }
    }
}

impl Default for Telescope {
    fn default() -> Self {
        Self::new()
    }
}

/// Middleware for integrating Telescope with Axum
#[derive(Clone)]
pub struct TelescopeMiddleware {
    telescope: Telescope,
}

impl TelescopeMiddleware {
    /// Get the underlying Telescope instance
    pub fn telescope(&self) -> &Telescope {
        &self.telescope
    }
}
