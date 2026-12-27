//! Health check HTTP endpoints

use axum::{
    http::StatusCode,
    response::{IntoResponse, Json, Response},
};
use serde_json::json;

/// Simple health check response
///
/// Minimal endpoint for basic availability checks (e.g., load balancers).
/// Always returns 200 OK if the application is running.
///
/// Mount at `/health` or `/healthz`:
///
/// ```rust,no_run
/// use axum::{Router, routing::get};
/// use rf_api::health_endpoint::health_check;
///
/// let app: Router = Router::new()
///     .route("/health", get(health_check));
/// ```
pub async fn health_check() -> impl IntoResponse {
    Json(json!({
        "status": "healthy",
    }))
}

/// Detailed health check with component status
///
/// Returns detailed health information including:
/// - Overall status
/// - Application and database status
/// - Application version
/// - Time of the check
///
/// Returns:
/// - 200: All components healthy
/// - 503: One or more components unhealthy
///
/// # Example
///
/// ```rust,no_run
/// use axum::{Router, routing::get};
/// use rf_api::health_endpoint::health_check_detailed;
///
/// let app: Router = Router::new()
///     .route("/health/detailed", get(health_check_detailed));
/// ```
pub async fn health_check_detailed() -> Response {
    build_detailed_response(&gather_probes().await)
}

fn build_detailed_response(probes: &[ProbeOutcome]) -> Response {
    let mut checks = vec![json!({
        "name": "application",
        "status": "healthy",
        "message": "Application is running",
    })];
    // Driver errors can contain private connection and schema information.
    checks.extend(probes.iter().map(|probe| {
        json!({
            "name": probe.name,
            "status": if probe.result.is_ok() { "healthy" } else { "unhealthy" },
        })
    }));
    let healthy = probes.iter().all(|probe| probe.result.is_ok());
    let code = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({
        "status": if healthy { "healthy" } else { "unhealthy" },
        "checks": checks,
        "version": env!("CARGO_PKG_VERSION"),
        "timestamp": jiff::Timestamp::now().to_string(),
    });

    (code, Json(body)).into_response()
}

/// Outcome of probing a single readiness dependency.
///
/// `name` is the dependency reported to callers (e.g. `"database"`); `result`
/// is `Ok(())` when the backend answered and `Err(reason)` when it did not.
struct ProbeOutcome {
    name: &'static str,
    result: Result<(), String>,
}

/// Probe the database facade with a trivial `SELECT 1`.
///
/// This runs a real round-trip through the process-global connection that
/// [`rf_orm::DB`] executes every query against, so it fails exactly when the
/// backend the app actually uses is unreachable — not on a hardcoded guess.
fn probe_database() -> Result<(), String> {
    rf_orm::DB::select("SELECT 1", &[]).map(|_| ())
}

/// A timed-out blocking query can keep running. Move its permit into the
/// worker so an unavailable database cannot fill the blocking thread pool.
async fn run_probe(
    permits: &'static tokio::sync::Semaphore,
    deadline: std::time::Duration,
    query: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let permit = permits
        .try_acquire()
        .map_err(|_| "probe capacity reached")?;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        query()
    });
    tokio::time::timeout(deadline, task)
        .await
        .map_err(|_| "probe timed out")?
        .map_err(|_| "probe worker stopped")?
}

async fn gather_probes() -> [ProbeOutcome; 1] {
    static PROBES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    [ProbeOutcome {
        name: "database",
        result: run_probe(&PROBES, std::time::Duration::from_secs(2), probe_database).await,
    }]
}

/// Build the readiness [`Response`] from a set of probe outcomes.
///
/// Returns `200 {status: ready}` when every probe succeeded, or
/// `503 {status: not_ready, failing: [...]}` naming each dependency that
/// failed. Kept separate from [`readiness_check`] so the failure path can be
/// tested with a deliberately unreachable dependency.
fn build_readiness_response(probes: &[ProbeOutcome]) -> Response {
    let failing: Vec<&str> = probes
        .iter()
        .filter(|p| p.result.is_err())
        .map(|p| p.name)
        .collect();

    let timestamp = jiff::Timestamp::now().to_string();

    if failing.is_empty() {
        (
            StatusCode::OK,
            Json(json!({
                "status": "ready",
                "timestamp": timestamp,
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "failing": failing,
                "timestamp": timestamp,
            })),
        )
            .into_response()
    }
}

/// Readiness probe endpoint
///
/// Indicates whether the application is ready to accept traffic.
/// Used by orchestrators like Kubernetes to determine when to route traffic.
///
/// Probes the backends that are actually wired into the framework (currently
/// the [`rf_orm::DB`] database via a trivial `SELECT 1`). Applications with
/// other required backends should check those in their own readiness route.
///
/// Returns:
/// - 200 `{status: ready}`: every probed dependency is reachable
/// - 503 `{status: not_ready, failing: [...]}`: one or more dependencies failed,
///   each named in `failing`
pub async fn readiness_check() -> Response {
    build_readiness_response(&gather_probes().await)
}

/// Liveness probe endpoint
///
/// Indicates whether the application is alive.
/// Used by orchestrators like Kubernetes to detect if a restart is needed.
///
/// Returns:
/// - 200: Application is alive
///
/// A stuck process is detected by the caller's response timeout.
pub async fn liveness_check() -> Response {
    // If this endpoint responds, the application is alive
    (
        StatusCode::OK,
        Json(json!({
            "status": "alive",
            "timestamp": jiff::Timestamp::now().to_string(),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn test_health_check() {
        let app = axum::Router::new().route("/health", axum::routing::get(health_check));
        let response = app
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({"status": "healthy"}));
    }

    #[tokio::test]
    async fn test_health_check_detailed() {
        let response = health_check_detailed().await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(
            body["checks"][1],
            json!({"name": "database", "status": "healthy"})
        );
    }

    #[tokio::test]
    async fn failing_probes_are_redacted_in_both_http_responses() {
        let probes = [ProbeOutcome {
            name: "database",
            result: Err("private connection details".into()),
        }];
        let response = build_detailed_response(&probes);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = json_body(response).await;
        assert_eq!(body["status"], "unhealthy");
        assert_eq!(
            body["checks"][1],
            json!({"name": "database", "status": "unhealthy"})
        );
        assert!(!body.to_string().contains("private connection details"));
        let ready = json_body(build_readiness_response(&probes)).await;
        assert_eq!(ready["failing"], json!(["database"]));
        assert!(!ready.to_string().contains("private connection details"));
    }

    #[tokio::test]
    async fn timed_out_probe_retains_capacity_until_worker_finishes() {
        use std::time::Duration;
        static PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
        let (release, pending) = std::sync::mpsc::channel::<()>();
        let result = run_probe(&PERMITS, Duration::from_millis(10), move || {
            let _ = pending.recv();
            Ok(())
        })
        .await;
        assert_eq!(result.unwrap_err(), "probe timed out");
        let busy = run_probe(&PERMITS, Duration::from_secs(1), || Ok(())).await;
        assert_eq!(busy.unwrap_err(), "probe capacity reached");
        drop(release);
        let permit = tokio::time::timeout(Duration::from_secs(5), PERMITS.acquire())
            .await
            .unwrap()
            .unwrap();
        drop(permit);
    }

    /// Decode a JSON body from a response for assertions.
    async fn json_body(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn test_readiness_check_ready_when_db_reachable() {
        // The DB facade defaults to a live in-memory SQLite connection, so the
        // real SELECT 1 probe succeeds and readiness must report ready.
        let response = readiness_check().await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        assert_eq!(body["status"], "ready");
    }

    #[tokio::test]
    async fn test_probe_database_succeeds_against_live_connection() {
        assert!(probe_database().is_ok());
    }

    #[tokio::test]
    async fn test_readiness_not_ready_names_failing_dependency() {
        // Simulate an unreachable database by capturing a genuine error from the
        // DB layer (a query the live connection rejects). This is the same
        // Err(...) a truly unreachable backend would yield, so the failure path
        // is exercised end-to-end rather than with a fabricated status.
        let real_db_error = rf_orm::DB::select("SELECT * FROM __rf_readiness_absent__", &[]);
        assert!(real_db_error.is_err());

        let probes = vec![ProbeOutcome {
            name: "database",
            result: real_db_error.map(|_| ()),
        }];

        let response = build_readiness_response(&probes);
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let body = json_body(response).await;
        assert_eq!(body["status"], "not_ready");
        assert!(body["failing"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d == "database"));
    }

    #[tokio::test]
    async fn test_liveness_check() {
        let response = liveness_check().await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}
