use super::{HealthRegistry, HealthStatus};
use axum::{
    extract::State,
    http::{header::CACHE_CONTROL, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde::Serialize;

/// Expose cached health and readiness alongside a process-only liveness check.
///
/// Start a periodic registry refresh, or call [`HealthRegistry::check_all`]
/// yourself. The endpoints never dispatch probes. Responses expose only the
/// overall status and prohibit intermediary caching.
pub fn health_router(registry: HealthRegistry) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/health/ready", get(readiness))
        .route("/health/live", get(liveness))
        .with_state(registry)
}

#[derive(Serialize)]
struct StatusBody {
    status: HealthStatus,
}

fn response(http: StatusCode, status: HealthStatus) -> impl IntoResponse {
    (
        http,
        [(CACHE_CONTROL, "no-store")],
        Json(StatusBody { status }),
    )
}

async fn health(State(registry): State<HealthRegistry>) -> impl IntoResponse {
    let status = registry.quick_check();
    let http = if status == HealthStatus::Unhealthy {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    response(http, status)
}

async fn readiness(State(registry): State<HealthRegistry>) -> impl IntoResponse {
    let status = registry.quick_check();
    let http = if status == HealthStatus::Healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    response(http, status)
}

async fn liveness() -> impl IntoResponse {
    response(StatusCode::OK, HealthStatus::Healthy)
}
