use axum::{
    body::{to_bytes, Body},
    http::{header::CACHE_CONTROL, Request, StatusCode},
    routing::get,
    Router,
};
use rf_metrics::health::{
    health_router, HealthRegistry, HealthStatus, SchedulerHealthChecker, SearchHealthChecker,
};
use serde_json::{json, Value};
use std::{
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::{interval, sleep, timeout},
};
use tower::ServiceExt;

async fn request(app: &Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    (
        response.status(),
        serde_json::from_slice(&to_bytes(response.into_body(), 512).await.unwrap()).unwrap(),
    )
}

async fn probe_search(addr: SocketAddr) -> io::Result<()> {
    let mut stream = TcpStream::connect(addr).await?;
    stream
        .write_all(b"GET /index/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).await?;
    if status.starts_with("HTTP/1.1 200 ") {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "private search endpoint {addr}: {status}"
        )))
    }
}

async fn wait_for_status(registry: &HealthRegistry, status: HealthStatus) {
    timeout(Duration::from_secs(5), async {
        while registry.quick_check() != status {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn background_probes_real_loopback_service_and_http_readiness_uses_redacted_cache() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let available = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let upstream = Router::new().route(
        "/index/health",
        get({
            let available = Arc::clone(&available);
            let calls = Arc::clone(&calls);
            move || {
                let available = available.load(Ordering::SeqCst);
                calls.fetch_add(1, Ordering::SeqCst);
                async move {
                    if available {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    }
                }
            }
        }),
    );
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let registry = HealthRegistry::new("private-version")
        .with_check_timeout(Duration::from_secs(5))
        .with_cache_ttl(Duration::from_secs(30));
    registry.register(
        "private-search-name",
        Arc::new(
            SearchHealthChecker
                .with_check(move || probe_search(addr))
                .with_timeout(Duration::from_secs(5)),
        ),
    );
    let app = health_router(registry.clone());
    assert_eq!(
        request(&app, "/health/ready").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"unhealthy"})
        )
    );
    assert_eq!(
        request(&app, "/health/live").await,
        (StatusCode::OK, json!({"status":"healthy"}))
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let refresh_registry = registry.clone();
    let refresh = tokio::spawn(async move {
        refresh_registry
            .refresh_periodically(interval(Duration::from_millis(50)))
            .await;
    });
    wait_for_status(&registry, HealthStatus::Healthy).await;
    assert_eq!(
        request(&app, "/health/ready").await,
        (StatusCode::OK, json!({"status":"healthy"}))
    );

    available.store(false, Ordering::SeqCst);
    wait_for_status(&registry, HealthStatus::Unhealthy).await;
    refresh.abort();
    assert!(refresh.await.unwrap_err().is_cancelled());
    assert!(calls.load(Ordering::SeqCst) >= 2);
    let health = registry.cached_health();
    assert_eq!(
        health.components["private-search-name"].message.as_deref(),
        Some("Dependency probe failed")
    );
    assert_eq!(
        request(&app, "/health").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"unhealthy"})
        )
    );
    assert_eq!(
        request(&app, "/health/ready").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"unhealthy"})
        )
    );
    upstream.abort();
}

#[tokio::test(start_paused = true)]
async fn readiness_reports_expired_cache_without_running_the_health_check() {
    let registry = HealthRegistry::new("1").with_cache_ttl(Duration::from_secs(2));
    let calls = Arc::new(AtomicUsize::new(0));
    let probe_calls = Arc::clone(&calls);
    registry.register(
        "search",
        Arc::new(SearchHealthChecker.with_check(move || {
            let count = Arc::clone(&probe_calls);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok::<(), ()>(())
            }
        })),
    );
    let app = health_router(registry.clone());
    registry.check_all().await;
    assert_eq!(request(&app, "/health/ready").await.0, StatusCode::OK);
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(
        request(&app, "/health/ready").await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn degraded_health_only_fails_readiness() {
    let registry = HealthRegistry::new("1");
    registry.register("scheduler", Arc::new(SchedulerHealthChecker::new()));
    registry.check_all().await;
    let app = health_router(registry);
    assert_eq!(
        request(&app, "/health").await,
        (StatusCode::OK, json!({"status":"degraded"}))
    );
    assert_eq!(
        request(&app, "/health/ready").await,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({"status":"degraded"})
        )
    );
    assert_eq!(
        request(&app, "/health/live").await,
        (StatusCode::OK, json!({"status":"healthy"}))
    );
}
