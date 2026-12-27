//! Metrics and monitoring for RustForge
//!
//! This crate provides Prometheus-compatible metrics:
//! - HTTP request metrics (duration, count, status codes)
//! - Scheduler task execution metrics
//! - Search query metrics
//! - Sharding operation metrics
//! - Custom counters and gauges
//! - Histograms for timing
//! - Health check system
//! - Metrics endpoint for Prometheus scraping

pub mod health;

use axum::{
    extract::MatchedPath,
    http::{Method, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Router,
};
use prometheus::{
    register_counter_vec, register_gauge, register_histogram_vec, CounterVec, Encoder, Gauge,
    HistogramVec, TextEncoder,
};
use std::time::Instant;

use prometheus::{register_counter, Counter as PrometheusCounter};

lazy_static::lazy_static! {
    /// HTTP request duration histogram
    pub static ref HTTP_REQUEST_DURATION: HistogramVec = register_histogram_vec!(
        "http_request_duration_seconds",
        "HTTP request duration in seconds",
        &["method", "path", "status"]
    ).unwrap();

    /// HTTP request counter
    pub static ref HTTP_REQUEST_COUNT: CounterVec = register_counter_vec!(
        "http_requests_total",
        "Total number of HTTP requests",
        &["method", "path", "status"]
    ).unwrap();

    /// Active connections gauge
    pub static ref ACTIVE_CONNECTIONS: Gauge = register_gauge!(
        "active_connections",
        "Number of active connections"
    ).unwrap();

    // Scheduler Metrics
    /// Total number of scheduled tasks executed
    pub static ref SCHEDULER_TASKS_EXECUTED: PrometheusCounter = register_counter!(
        "scheduler_tasks_executed_total",
        "Total number of scheduled tasks executed"
    ).unwrap();

    /// Total number of failed scheduled tasks
    pub static ref SCHEDULER_TASKS_FAILED: PrometheusCounter = register_counter!(
        "scheduler_tasks_failed_total",
        "Total number of failed scheduled tasks"
    ).unwrap();

    /// Scheduler task execution duration
    pub static ref SCHEDULER_TASK_DURATION: HistogramVec = register_histogram_vec!(
        "scheduler_task_duration_seconds",
        "Scheduler task execution duration in seconds",
        &["task_name"]
    ).unwrap();

    // Search Metrics
    /// Total number of search queries
    pub static ref SEARCH_QUERIES: PrometheusCounter = register_counter!(
        "search_queries_total",
        "Total number of search queries executed"
    ).unwrap();

    /// Search query duration
    pub static ref SEARCH_DURATION: prometheus::Histogram = prometheus::register_histogram!(
        "search_duration_seconds",
        "Search query execution duration in seconds"
    ).unwrap();

    /// Total number of failed search queries
    pub static ref SEARCH_ERRORS: PrometheusCounter = register_counter!(
        "search_errors_total",
        "Total number of failed search queries"
    ).unwrap();

    // Sharding Metrics
    /// Total number of shard queries
    pub static ref SHARD_QUERIES: PrometheusCounter = register_counter!(
        "shard_queries_total",
        "Total number of queries executed on shards"
    ).unwrap();

    /// Shard query duration
    pub static ref SHARD_QUERY_DURATION: HistogramVec = register_histogram_vec!(
        "shard_query_duration_seconds",
        "Shard query execution duration in seconds",
        &["shard_id"]
    ).unwrap();

    /// Total number of failed shard queries
    pub static ref SHARD_QUERY_ERRORS: PrometheusCounter = register_counter!(
        "shard_query_errors_total",
        "Total number of failed shard queries"
    ).unwrap();

    // Cache Metrics
    /// Cache hits counter
    pub static ref CACHE_HITS: PrometheusCounter = register_counter!(
        "cache_hits_total",
        "Total number of cache hits"
    ).unwrap();

    /// Cache misses counter
    pub static ref CACHE_MISSES: PrometheusCounter = register_counter!(
        "cache_misses_total",
        "Total number of cache misses"
    ).unwrap();
}

/// Metrics middleware for Axum
pub async fn metrics_middleware(
    req: Request<axum::body::Body>,
    next: Next,
) -> Result<Response, StatusCode> {
    let start = Instant::now();
    let method = match *req.method() {
        Method::GET
        | Method::HEAD
        | Method::POST
        | Method::PUT
        | Method::PATCH
        | Method::DELETE
        | Method::OPTIONS
        | Method::CONNECT
        | Method::TRACE => req.method().as_str().to_owned(),
        _ => "OTHER".to_owned(),
    };
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| "<unmatched>".to_string());

    struct ActiveRequest;
    impl Drop for ActiveRequest {
        fn drop(&mut self) {
            ACTIVE_CONNECTIONS.dec();
        }
    }
    ACTIVE_CONNECTIONS.inc();
    let _active_request = ActiveRequest;

    let response = next.run(req).await;

    let duration = start.elapsed().as_secs_f64();
    let status = response.status().as_u16().to_string();

    HTTP_REQUEST_DURATION
        .with_label_values(&[method.as_str(), &path, &status])
        .observe(duration);

    HTTP_REQUEST_COUNT
        .with_label_values(&[method.as_str(), &path, &status])
        .inc();

    Ok(response)
}

/// Metrics endpoint handler
pub async fn metrics_handler() -> impl IntoResponse {
    let encoder = TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buffer = Vec::new();

    if let Err(e) = encoder.encode(&metric_families, &mut buffer) {
        eprintln!("Failed to encode metrics: {}", e);
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to encode metrics".to_string(),
        );
    }

    let output = match String::from_utf8(buffer) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to convert metrics to string: {}", e);
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to encode metrics to UTF-8".to_string(),
            );
        }
    };

    (StatusCode::OK, output)
}

/// Create a router with metrics endpoint
pub fn metrics_router() -> Router {
    Router::new().route("/metrics", axum::routing::get(metrics_handler))
}

/// Custom counter for application-specific metrics
pub struct Counter {
    inner: prometheus::Counter,
}

impl Counter {
    /// Create a new counter
    pub fn new(name: &str, help: &str) -> Result<Self, prometheus::Error> {
        let counter = prometheus::register_counter!(name, help)?;
        Ok(Self { inner: counter })
    }

    /// Increment the counter by 1
    pub fn inc(&self) {
        self.inner.inc();
    }

    /// Increment the counter by a specific amount
    pub fn inc_by(&self, v: f64) {
        self.inner.inc_by(v);
    }

    /// Get the current value
    pub fn get(&self) -> f64 {
        self.inner.get()
    }
}

/// Custom gauge for application-specific metrics
pub struct CustomGauge {
    inner: Gauge,
}

impl CustomGauge {
    /// Create a new gauge
    pub fn new(name: &str, help: &str) -> Result<Self, prometheus::Error> {
        let gauge = prometheus::register_gauge!(name, help)?;
        Ok(Self { inner: gauge })
    }

    /// Set the gauge to a specific value
    pub fn set(&self, v: f64) {
        self.inner.set(v);
    }

    /// Increment the gauge
    pub fn inc(&self) {
        self.inner.inc();
    }

    /// Decrement the gauge
    pub fn dec(&self) {
        self.inner.dec();
    }

    /// Add to the gauge
    pub fn add(&self, v: f64) {
        self.inner.add(v);
    }

    /// Subtract from the gauge
    pub fn sub(&self, v: f64) {
        self.inner.sub(v);
    }

    /// Get the current value
    pub fn get(&self) -> f64 {
        self.inner.get()
    }
}

/// Histogram for timing operations
pub struct Histogram {
    inner: prometheus::Histogram,
}

impl Histogram {
    /// Create a new histogram
    pub fn new(name: &str, help: &str) -> Result<Self, prometheus::Error> {
        let histogram = prometheus::register_histogram!(name, help)?;
        Ok(Self { inner: histogram })
    }

    /// Observe a value
    pub fn observe(&self, v: f64) {
        self.inner.observe(v);
    }

    /// Time an operation
    pub fn start_timer(&self) -> prometheus::HistogramTimer {
        self.inner.start_timer()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::util::ServiceExt;

    #[test]
    fn test_counter_creation() {
        let counter = Counter::new("test_counter_1", "Test counter").unwrap();
        assert_eq!(counter.get(), 0.0);

        counter.inc();
        assert_eq!(counter.get(), 1.0);

        counter.inc_by(5.0);
        assert_eq!(counter.get(), 6.0);
    }

    #[test]
    fn test_gauge_creation() {
        let gauge = CustomGauge::new("test_gauge_1", "Test gauge").unwrap();
        assert_eq!(gauge.get(), 0.0);

        gauge.set(10.0);
        assert_eq!(gauge.get(), 10.0);

        gauge.inc();
        assert_eq!(gauge.get(), 11.0);

        gauge.dec();
        assert_eq!(gauge.get(), 10.0);

        gauge.add(5.0);
        assert_eq!(gauge.get(), 15.0);

        gauge.sub(3.0);
        assert_eq!(gauge.get(), 12.0);
    }

    #[test]
    fn test_histogram_creation() {
        let histogram = Histogram::new("test_histogram_1", "Test histogram").unwrap();
        histogram.observe(0.5);
        histogram.observe(1.0);
        histogram.observe(1.5);
        // Histogram doesn't have a simple get() method, but we can verify it doesn't panic
    }

    #[tokio::test]
    async fn test_metrics_router() {
        let app = metrics_router();

        // Create a test request
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn test_metrics_handler() {
        let response = metrics_handler().await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[test]
    fn test_active_connections_gauge() {
        let initial = ACTIVE_CONNECTIONS.get();
        ACTIVE_CONNECTIONS.inc();
        assert_eq!(ACTIVE_CONNECTIONS.get(), initial + 1.0);
        ACTIVE_CONNECTIONS.dec();
        assert_eq!(ACTIVE_CONNECTIONS.get(), initial);
    }

    #[test]
    fn test_http_request_metrics() {
        // Test that metrics don't panic when recording
        HTTP_REQUEST_COUNT
            .with_label_values(&["GET", "/test", "200"])
            .inc();

        HTTP_REQUEST_DURATION
            .with_label_values(&["POST", "/api", "201"])
            .observe(0.123);

        // Verify we can gather metrics without error
        let families = prometheus::gather();
        assert!(!families.is_empty());
    }
}
