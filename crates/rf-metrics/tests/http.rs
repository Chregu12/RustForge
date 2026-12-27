use axum::{
    body::{to_bytes, Body},
    http::{header::CONTENT_TYPE, Request, StatusCode},
    middleware,
    routing::get,
    Router,
};
use rf_metrics::{metrics_middleware, metrics_router, ACTIVE_CONNECTIONS};
use tower::ServiceExt;

#[tokio::test]
async fn scrape_uses_bounded_labels_and_releases_cancelled_handlers() {
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let signal = started.clone();
    let app = Router::new()
        .route("/post/{id}", get(|| async { "ok" }))
        .route(
            "/hold",
            get(move || async move {
                signal.notify_one();
                std::future::pending::<()>().await;
            }),
        )
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(middleware::from_fn(metrics_middleware))
        .merge(metrics_router());

    let request = |method, path| {
        Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .unwrap()
    };
    let pending = tokio::spawn(app.clone().oneshot(request("GET", "/hold")));
    tokio::time::timeout(std::time::Duration::from_secs(3), started.notified())
        .await
        .unwrap();
    assert_eq!(ACTIVE_CONNECTIONS.get(), 1.0);
    pending.abort();
    assert!(pending.await.unwrap_err().is_cancelled());
    assert_eq!(ACTIVE_CONNECTIONS.get(), 0.0);

    for (method, uri, status) in [
        ("GET", "/post/103?name=private", 200),
        ("GET", "/post/765", 200),
        ("GET", "/private", 404),
        ("GET", "/missing", 404),
        ("CUSTOM", "/post/765", 405),
    ] {
        let response = app.clone().oneshot(request(method, uri)).await.unwrap();
        assert_eq!(response.status(), status);
    }

    let scrape = app.oneshot(request("GET", "/metrics")).await.unwrap();
    assert_eq!(scrape.status(), StatusCode::OK);
    assert_eq!(scrape.headers()[CONTENT_TYPE], prometheus::TEXT_FORMAT);
    let text =
        String::from_utf8(to_bytes(scrape.into_body(), 65536).await.unwrap().to_vec()).unwrap();
    for line in [
        r#"http_requests_total{method="GET",path="/post/{id}",status="200"} 2"#,
        r#"http_requests_total{method="GET",path="<unmatched>",status="404"} 2"#,
        r#"http_requests_total{method="OTHER",path="/post/{id}",status="405"} 1"#,
        r#"http_request_duration_seconds_count{method="GET",path="/post/{id}",status="200"} 2"#,
        "active_connections 0",
    ] {
        assert!(
            text.lines().any(|found| line == found),
            "Missing {line} in {text}"
        );
    }
    for value in [
        "private",
        "missing",
        "CUSTOM",
        "/post/765",
        "/post/103",
        "/hold",
    ] {
        assert!(!text.contains(value));
    }
}
