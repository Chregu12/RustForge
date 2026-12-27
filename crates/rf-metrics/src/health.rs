//! Health check system for monitoring component status
//!
//! Provides health checks for various components of the application.

use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};
use tokio::{
    sync::Mutex,
    task::JoinSet,
    time::{timeout, Instant, Interval, MissedTickBehavior},
};

mod http;
pub use http::health_router;

const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30);

/// Overall health status
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HealthStatus {
    /// All systems operational
    Healthy,
    /// Some non-critical issues detected
    Degraded,
    /// Critical issues detected
    Unhealthy,
}

impl HealthStatus {
    /// Get HTTP status code for this health status
    pub fn http_status(&self) -> u16 {
        match self {
            HealthStatus::Healthy => 200,
            HealthStatus::Degraded => 200,
            HealthStatus::Unhealthy => 503,
        }
    }
}

/// Component-specific health information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentHealth {
    /// Current status of the component
    pub status: HealthStatus,
    /// Optional message describing the status
    pub message: Option<String>,
    /// Last time this component was checked
    pub last_check: Option<SystemTime>,
    /// Response time in milliseconds
    pub response_time_ms: Option<u64>,
}

impl ComponentHealth {
    /// Create a healthy component status
    pub fn healthy() -> Self {
        Self {
            status: HealthStatus::Healthy,
            message: None,
            last_check: Some(SystemTime::now()),
            response_time_ms: None,
        }
    }

    /// Create a degraded component status
    pub fn degraded(message: impl Into<String>) -> Self {
        Self {
            status: HealthStatus::Degraded,
            message: Some(message.into()),
            last_check: Some(SystemTime::now()),
            response_time_ms: None,
        }
    }

    /// Create an unhealthy component status
    pub fn unhealthy(message: impl Into<String>) -> Self {
        Self {
            status: HealthStatus::Unhealthy,
            message: Some(message.into()),
            last_check: Some(SystemTime::now()),
            response_time_ms: None,
        }
    }

    /// Set the response time
    pub fn with_response_time(mut self, ms: u64) -> Self {
        self.response_time_ms = Some(ms);
        self
    }
}

/// Overall health check result
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthCheck {
    /// Overall system status
    pub status: HealthStatus,
    /// Individual component statuses
    pub components: HashMap<String, ComponentHealth>,
    /// Timestamp of the health check
    pub timestamp: SystemTime,
    /// Application version
    pub version: String,
}

impl HealthCheck {
    /// Create a new health check
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            status: HealthStatus::Healthy,
            components: HashMap::new(),
            timestamp: SystemTime::now(),
            version: version.into(),
        }
    }

    /// Add a component health status
    pub fn add_component(&mut self, name: impl Into<String>, health: ComponentHealth) {
        self.components.insert(name.into(), health);
        self.update_overall_status();
    }

    /// Update the overall status based on component statuses
    fn update_overall_status(&mut self) {
        self.status = self
            .components
            .values()
            .map(|component| component.status)
            .max()
            .unwrap_or(HealthStatus::Healthy);
    }
}

/// Health checker trait for components
#[async_trait::async_trait]
pub trait HealthChecker: Send + Sync {
    /// Check the health of this component
    async fn check_health(&self) -> ComponentHealth;
}

struct RegisteredCheck {
    checker: Arc<dyn HealthChecker>,
    completed: RwLock<Option<CompletedCheck>>,
}

struct CompletedCheck {
    at: Instant,
    health: ComponentHealth,
}

impl CompletedCheck {
    fn is_fresh(&self, now: Instant, ttl: Duration) -> bool {
        now.saturating_duration_since(self.at) < ttl
    }
}

/// Registry of dependency health checks and their most recent results.
#[derive(Clone)]
pub struct HealthRegistry {
    checkers: Arc<RwLock<HashMap<String, Arc<RegisteredCheck>>>>,
    refresh_lock: Arc<Mutex<()>>,
    version: String,
    check_timeout: Duration,
    cache_ttl: Duration,
}

impl HealthRegistry {
    /// Create a registry with a two-second check timeout and a 30-second cache TTL.
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            checkers: Arc::new(RwLock::new(HashMap::new())),
            refresh_lock: Arc::new(Mutex::new(())),
            version: version.into(),
            check_timeout: DEFAULT_CHECK_TIMEOUT,
            cache_ttl: DEFAULT_CACHE_TTL,
        }
    }

    /// Set the maximum time to wait for each component. Configure before sharing the registry.
    pub fn with_check_timeout(mut self, timeout: Duration) -> Self {
        self.check_timeout = timeout;
        self
    }

    /// Set how long a completed result stays valid. Configure before sharing the registry.
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Register a component. Replacing a component invalidates its cached result.
    pub fn register(&self, name: impl Into<String>, checker: Arc<dyn HealthChecker>) {
        let name = name.into();
        let replaced = self.checkers.write().unwrap().insert(
            name,
            Arc::new(RegisteredCheck {
                checker,
                completed: RwLock::new(None),
            }),
        );
        drop(replaced);
    }

    /// Run the currently registered checks concurrently and store their completed results.
    ///
    /// Refreshes are serialized across clones. A checker registered during the
    /// run remains unhealthy until it completes a subsequent refresh.
    pub async fn check_all(&self) -> HealthCheck {
        let _refresh = self.refresh_lock.lock().await;
        let checkers: Vec<_> = self.checkers.read().unwrap().values().cloned().collect();
        let mut jobs = JoinSet::new();
        let mut pending = HashMap::with_capacity(checkers.len());
        for entry in checkers {
            let checker = Arc::clone(&entry.checker);
            let check_timeout = self.check_timeout;
            let task = jobs.spawn(async move {
                let started = Instant::now();
                let mut health = match timeout(check_timeout, checker.check_health()).await {
                    Ok(health) => health,
                    Err(_) => ComponentHealth::unhealthy("Health check timed out"),
                };
                let at = Instant::now();
                if health.last_check.is_some() {
                    health.response_time_ms.get_or_insert_with(|| {
                        u64::try_from(at.duration_since(started).as_millis()).unwrap_or(u64::MAX)
                    });
                }
                CompletedCheck { at, health }
            });
            pending.insert(task.id(), entry);
        }

        while let Some(result) = jobs.join_next_with_id().await {
            let (id, completed) = match result {
                Ok(value) => value,
                Err(error) => (
                    error.id(),
                    CompletedCheck {
                        at: Instant::now(),
                        health: ComponentHealth::unhealthy("Health check failed"),
                    },
                ),
            };
            let entry = pending.remove(&id).expect("registered health check task");
            *entry.completed.write().unwrap() = Some(completed);
        }

        self.cached_health()
    }

    /// Read the latest valid results without running any probes.
    ///
    /// Missing and expired results are unhealthy. An expired component keeps
    /// the timestamp of its last actual check.
    pub fn cached_health(&self) -> HealthCheck {
        let now = Instant::now();
        let checkers = self.checkers.read().unwrap();
        let components = checkers
            .iter()
            .map(|(name, entry)| {
                let guard = entry.completed.read().unwrap();
                let health = match guard.as_ref() {
                    Some(done) if done.is_fresh(now, self.cache_ttl) => done.health.clone(),
                    previous => ComponentHealth {
                        status: HealthStatus::Unhealthy,
                        message: Some(
                            if previous.is_some() {
                                "Health check result expired"
                            } else {
                                "Health check has not run"
                            }
                            .into(),
                        ),
                        last_check: previous.and_then(|done| done.health.last_check),
                        response_time_ms: previous.and_then(|done| done.health.response_time_ms),
                    },
                };
                (name.clone(), health)
            })
            .collect();
        self.snapshot(components)
    }

    /// Read the aggregate cached health without running probes or copying their details.
    pub fn quick_check(&self) -> HealthStatus {
        let now = Instant::now();
        self.checkers
            .read()
            .unwrap()
            .values()
            .map(|entry| {
                entry
                    .completed
                    .read()
                    .unwrap()
                    .as_ref()
                    .filter(|done| done.is_fresh(now, self.cache_ttl))
                    .map_or(HealthStatus::Unhealthy, |done| done.health.status)
            })
            .max()
            .unwrap_or(HealthStatus::Unhealthy)
    }

    /// Refresh the cache on each interval tick until this future is cancelled.
    ///
    /// Tokio intervals tick immediately on the first run. Use an interval
    /// shorter than the cache TTL, allowing time for the probes to complete.
    pub async fn refresh_periodically(&self, mut interval: Interval) {
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            self.check_all().await;
        }
    }

    fn snapshot(&self, components: HashMap<String, ComponentHealth>) -> HealthCheck {
        let mut health = HealthCheck {
            components,
            ..HealthCheck::new(&self.version)
        };
        health.status = health
            .components
            .values()
            .map(|component| component.status)
            .max()
            .unwrap_or(HealthStatus::Unhealthy);
        health
    }
}

type ProbeFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// A dependency check configured with an asynchronous probe.
pub struct ProbeHealthChecker {
    probe: Box<dyn Fn() -> ProbeFuture + Send + Sync>,
    timeout: Duration,
}

impl ProbeHealthChecker {
    fn new<F, Fut, E>(probe: F) -> Self
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
    {
        Self {
            probe: Box::new(move || {
                let future = probe();
                Box::pin(async move { future.await.is_ok() })
            }),
            timeout: DEFAULT_CHECK_TIMEOUT,
        }
    }

    /// Set the timeout for this probe. The registry's timeout still applies.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[async_trait::async_trait]
impl HealthChecker for ProbeHealthChecker {
    async fn check_health(&self) -> ComponentHealth {
        let started = Instant::now();
        let health = match timeout(self.timeout, async { (self.probe)().await }).await {
            Ok(true) => ComponentHealth::healthy(),
            Ok(false) => ComponentHealth::unhealthy("Dependency probe failed"),
            Err(_) => ComponentHealth::unhealthy("Dependency probe timed out"),
        };
        health.with_response_time(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX))
    }
}

/// Database health checker. Supply a real probe before using it for readiness.
pub struct DatabaseHealthChecker;

impl DatabaseHealthChecker {
    /// Create an unconfigured checker. The registry supplies the display name.
    pub fn new(_name: impl Into<String>) -> Self {
        Self
    }

    /// Configure a database probe using the application's connection pool.
    ///
    /// A successful probe must verify that a query actually completed. Errors
    /// are reduced to a generic failure without exposing backend details.
    pub fn with_check<F, Fut, E>(self, probe: F) -> ProbeHealthChecker
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
    {
        ProbeHealthChecker::new(probe)
    }
}

#[async_trait::async_trait]
impl HealthChecker for DatabaseHealthChecker {
    async fn check_health(&self) -> ComponentHealth {
        let mut health = ComponentHealth::unhealthy("Database health probe is not configured");
        health.last_check = None;
        health
    }
}

/// Scheduler health checker
pub struct SchedulerHealthChecker {
    last_execution: Arc<RwLock<Option<SystemTime>>>,
}

impl SchedulerHealthChecker {
    pub fn new() -> Self {
        Self {
            last_execution: Arc::new(RwLock::new(None)),
        }
    }

    pub fn record_execution(&self) {
        let mut last = self.last_execution.write().unwrap();
        *last = Some(SystemTime::now());
    }
}

impl Default for SchedulerHealthChecker {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl HealthChecker for SchedulerHealthChecker {
    async fn check_health(&self) -> ComponentHealth {
        let last_exec = *self.last_execution.read().unwrap();

        match last_exec {
            Some(time) => match SystemTime::now().duration_since(time) {
                Ok(duration) => {
                    if duration > Duration::from_secs(300) {
                        ComponentHealth::degraded("No task execution in last 5 minutes")
                    } else {
                        ComponentHealth::healthy()
                    }
                }
                Err(_) => ComponentHealth::degraded("Clock skew detected"),
            },
            None => ComponentHealth::degraded("Scheduler has not executed any tasks"),
        }
    }
}

/// Search health checker. Supply a real probe before using it for readiness.
pub struct SearchHealthChecker;

impl SearchHealthChecker {
    /// Create an unconfigured checker.
    pub fn new() -> Self {
        Self
    }

    /// Configure a probe that verifies the application's actual search service.
    ///
    /// Return success only when the service is ready to accept the application's
    /// requests. Backend errors are discarded rather than published.
    pub fn with_check<F, Fut, E>(self, probe: F) -> ProbeHealthChecker
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<(), E>> + Send + 'static,
    {
        ProbeHealthChecker::new(probe)
    }
}

impl Default for SearchHealthChecker {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl HealthChecker for SearchHealthChecker {
    async fn check_health(&self) -> ComponentHealth {
        let mut health = ComponentHealth::unhealthy("Search health probe is not configured");
        health.last_check = None;
        health
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_health_status() {
        assert_eq!(HealthStatus::Healthy.http_status(), 200);
        assert_eq!(HealthStatus::Degraded.http_status(), 200);
        assert_eq!(HealthStatus::Unhealthy.http_status(), 503);
    }

    #[test]
    fn test_component_health() {
        let healthy = ComponentHealth::healthy();
        assert_eq!(healthy.status, HealthStatus::Healthy);
        assert!(healthy.message.is_none());

        let degraded = ComponentHealth::degraded("Low memory");
        assert_eq!(degraded.status, HealthStatus::Degraded);
        assert_eq!(degraded.message, Some("Low memory".to_string()));

        let unhealthy = ComponentHealth::unhealthy("Database down");
        assert_eq!(unhealthy.status, HealthStatus::Unhealthy);
        assert_eq!(unhealthy.message, Some("Database down".to_string()));
    }

    #[test]
    fn test_health_check() {
        let mut check = HealthCheck::new("1.0.0");
        assert_eq!(check.status, HealthStatus::Healthy);

        check.add_component("database", ComponentHealth::healthy());
        assert_eq!(check.status, HealthStatus::Healthy);

        check.add_component("cache", ComponentHealth::degraded("High latency"));
        assert_eq!(check.status, HealthStatus::Degraded);

        check.add_component("scheduler", ComponentHealth::unhealthy("Not running"));
        assert_eq!(check.status, HealthStatus::Unhealthy);
    }

    #[tokio::test]
    async fn test_health_registry() {
        let registry = HealthRegistry::new("1.0.0");

        registry.register("database", Arc::new(DatabaseHealthChecker::new("test_db")));
        registry.register("search", Arc::new(SearchHealthChecker::new()));

        let health = registry.check_all().await;
        assert_eq!(health.components.len(), 2);
        assert!(health.components.contains_key("database"));
        assert!(health.components.contains_key("search"));
    }

    #[tokio::test]
    async fn unconfigured_dependency_checks_fail_closed_and_probe_errors_are_redacted() {
        let database = DatabaseHealthChecker::new("database").check_health().await;
        let search = SearchHealthChecker.check_health().await;
        for health in [database, search] {
            assert_eq!(health.status, HealthStatus::Unhealthy);
            assert!(health.last_check.is_none());
            assert!(health.response_time_ms.is_none());
        }

        let probe = DatabaseHealthChecker::new("db")
            .with_check(|| async { Err("postgres://db-user:fake-secret@internal-host/db") });
        let health = probe.check_health().await;
        assert_eq!(health.status, HealthStatus::Unhealthy);
        assert_eq!(health.message.as_deref(), Some("Dependency probe failed"));
        assert!(health.response_time_ms.is_some());

        let probe = DatabaseHealthChecker::new("db").with_check(|| async { Ok::<(), ()>(()) });
        assert_eq!(probe.check_health().await.status, HealthStatus::Healthy);
    }

    #[tokio::test(start_paused = true)]
    async fn registry_cache_tracks_results_expiry_and_replacement_across_clones() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let registry = HealthRegistry::new("1").with_cache_ttl(Duration::from_secs(2));
        let shared = registry.clone();
        assert_eq!(shared.quick_check(), HealthStatus::Unhealthy);
        assert_eq!(registry.check_all().await.status, HealthStatus::Unhealthy);

        let available = Arc::new(AtomicBool::new(true));
        let checks = Arc::new(AtomicUsize::new(0));
        let available_to_probe = Arc::clone(&available);
        let checks_in_probe = Arc::clone(&checks);
        let probe = SearchHealthChecker.with_check(move || {
            let available = Arc::clone(&available_to_probe);
            let checks = Arc::clone(&checks_in_probe);
            async move {
                checks.fetch_add(1, Ordering::SeqCst);
                available.load(Ordering::SeqCst).then_some(()).ok_or(())
            }
        });
        registry.register("search", Arc::new(probe));
        let missing = shared.cached_health();
        assert_eq!(missing.status, HealthStatus::Unhealthy);
        assert!(missing.components["search"].last_check.is_none());
        assert_eq!(checks.load(Ordering::SeqCst), 0);

        let checked = registry.check_all().await;
        let cached_at = checked.components["search"].last_check;
        assert!(cached_at.is_some());
        assert_eq!(shared.quick_check(), HealthStatus::Healthy);

        available.store(false, Ordering::SeqCst);
        assert_eq!(shared.cached_health().status, HealthStatus::Healthy);
        assert_eq!(checks.load(Ordering::SeqCst), 1);
        tokio::time::advance(Duration::from_secs(2)).await;
        let expired = shared.cached_health();
        assert_eq!(shared.quick_check(), HealthStatus::Unhealthy);
        assert_eq!(expired.components["search"].last_check, cached_at);
        assert_eq!(
            expired.components["search"].message.as_deref(),
            Some("Health check result expired")
        );
        assert_eq!(checks.load(Ordering::SeqCst), 1);

        assert_eq!(shared.check_all().await.status, HealthStatus::Unhealthy);
        assert_eq!(checks.load(Ordering::SeqCst), 2);
        assert_eq!(
            registry.cached_health().components["search"]
                .message
                .as_deref(),
            Some("Dependency probe failed")
        );

        available.store(true, Ordering::SeqCst);
        assert_eq!(shared.check_all().await.status, HealthStatus::Healthy);
        registry.register("search", Arc::new(SearchHealthChecker));
        assert_eq!(shared.quick_check(), HealthStatus::Unhealthy);
        assert!(shared.cached_health().components["search"]
            .last_check
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn checks_have_independent_timeouts_and_panics_fail_closed() {
        struct PanickingCheck;
        #[async_trait::async_trait]
        impl HealthChecker for PanickingCheck {
            async fn check_health(&self) -> ComponentHealth {
                panic!("private panic details");
            }
        }

        let registry = HealthRegistry::new("1").with_check_timeout(Duration::from_millis(100));
        for name in ["database", "search"] {
            registry.register(
                name,
                Arc::new(
                    DatabaseHealthChecker::new(name)
                        .with_check(std::future::pending::<Result<(), ()>>),
                ),
            );
        }
        registry.register("custom", Arc::new(PanickingCheck));
        let start = Instant::now();
        let health = registry.check_all().await;
        assert_eq!(start.elapsed(), Duration::from_millis(100));
        assert_eq!(health.status, HealthStatus::Unhealthy);
        assert_eq!(registry.quick_check(), HealthStatus::Unhealthy);
        for name in ["database", "search"] {
            assert_eq!(
                health.components[name].message.as_deref(),
                Some("Health check timed out")
            );
            assert_eq!(health.components[name].response_time_ms, Some(100));
        }
        assert_eq!(
            health.components["custom"].message.as_deref(),
            Some("Health check failed")
        );

        let probe = SearchHealthChecker
            .with_check(std::future::pending::<Result<(), ()>>)
            .with_timeout(Duration::from_millis(20));
        let health = probe.check_health().await;
        assert_eq!(
            health.message.as_deref(),
            Some("Dependency probe timed out")
        );
        assert_eq!(health.response_time_ms, Some(20));
    }

    #[tokio::test(start_paused = true)]
    async fn cache_freshness_is_measured_per_completed_check() {
        let registry = HealthRegistry::new("1").with_cache_ttl(Duration::from_millis(100));
        registry.register(
            "fast",
            Arc::new(SearchHealthChecker.with_check(|| async { Ok::<(), ()>(()) })),
        );
        registry.register(
            "slow",
            Arc::new(SearchHealthChecker.with_check(|| async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok::<(), ()>(())
            })),
        );
        let health = registry.check_all().await;
        assert_eq!(health.status, HealthStatus::Unhealthy);
        assert_eq!(
            health.components["fast"].message.as_deref(),
            Some("Health check result expired")
        );
        assert_eq!(health.components["slow"].status, HealthStatus::Healthy);
        assert_eq!(registry.quick_check(), HealthStatus::Unhealthy);
    }

    #[tokio::test(start_paused = true)]
    async fn replacing_an_in_flight_check_does_not_publish_its_old_result() {
        use tokio::sync::Notify;

        let registry = HealthRegistry::new("1");
        let started = Arc::new(Notify::new());
        let finish = Arc::new(Notify::new());
        let started_in_check = Arc::clone(&started);
        let finish_in_check = Arc::clone(&finish);
        registry.register(
            "database",
            Arc::new(DatabaseHealthChecker::new("database").with_check(move || {
                let started = Arc::clone(&started_in_check);
                let finish = Arc::clone(&finish_in_check);
                async move {
                    started.notify_one();
                    finish.notified().await;
                    Ok::<(), ()>(())
                }
            })),
        );

        let old_registry = registry.clone();
        let old_check = tokio::spawn(async move { old_registry.check_all().await });
        started.notified().await;
        registry.register(
            "database",
            Arc::new(DatabaseHealthChecker::new("replacement")),
        );
        finish.notify_one();
        assert_eq!(old_check.await.unwrap().status, HealthStatus::Unhealthy);
        assert_eq!(registry.quick_check(), HealthStatus::Unhealthy);
        assert!(registry.cached_health().components["database"]
            .last_check
            .is_none());
    }

    #[tokio::test]
    async fn test_scheduler_health_checker() {
        let checker = SchedulerHealthChecker::new();

        // Initially should be degraded (no executions)
        let health = checker.check_health().await;
        assert_eq!(health.status, HealthStatus::Degraded);

        // After recording execution, should be healthy
        checker.record_execution();
        let health = checker.check_health().await;
        assert_eq!(health.status, HealthStatus::Healthy);
    }
}
