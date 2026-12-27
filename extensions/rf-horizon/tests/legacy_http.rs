use axum::{
    body::{to_bytes, Body},
    extract::Request,
    http::{header, StatusCode},
    middleware::{self, Next},
    response::Response,
    Router,
};
use futures::StreamExt;
use rf_horizon::{routes, routes_with_gate, AppState, Dashboard, Horizon, LegacyGate};
use rf_jobs::{JobPayload, QueueManager};
use serde_json::{json, Value};
use std::{future::IntoFuture, net::IpAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest};
use tower::ServiceExt;
use uuid::Uuid;

const ORIGIN: &str = "https://dashboard.example";
const INTENT: &str = "x-rustforge-horizon-intent";

#[derive(Clone)]
struct Operator;

fn gate() -> LegacyGate {
    LegacyGate::new(|request| request.extensions().get::<Operator>().is_some())
        .with_browser_origin(ORIGIN)
        .unwrap()
}

fn request(method: &str, path: &str, operator: bool) -> Request {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    if operator {
        request.extensions_mut().insert(Operator);
    }
    request
}

fn authorize_write(request: &mut Request) {
    request
        .headers_mut()
        .insert(INTENT, "write".parse().unwrap());
    request
        .headers_mut()
        .insert(header::ORIGIN, ORIGIN.parse().unwrap());
}

async fn dormant_queue() -> QueueManager {
    QueueManager::new("redis://127.0.0.1:1/0").await.unwrap()
}

async fn body_json(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 32_768).await.unwrap()).unwrap()
}

#[tokio::test]
async fn legacy_entry_points_deny_access_before_reading_the_backend() {
    let state = AppState::new(Horizon::new(), dormant_queue().await);
    let app = routes(state.clone());
    for (method, path) in [
        ("GET", "/horizon"),
        ("GET", "/horizon/api/stats"),
        ("GET", "/horizon/api/failed"),
        ("GET", "/horizon/ws"),
        ("DELETE", "/horizon/api/failed"),
        ("POST", "/horizon/api/failed/batch-retry"),
    ] {
        let mut req = request(method, path, true);
        authorize_write(&mut req);
        let response = app.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
    }

    let dashboard = Dashboard::new(Horizon::new()).router();
    assert_eq!(
        dashboard
            .oneshot(request("GET", "/api/status", true))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN,
    );

    let direct_ws = Router::new()
        .route("/ws", axum::routing::get(rf_horizon::ws_handler))
        .with_state(std::sync::Arc::new(state));
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = socket.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(socket, direct_ws).into_future());
    let denied = connect_async(format!("ws://{address}/ws"))
        .await
        .unwrap_err();
    assert!(
        matches!(denied, tokio_tungstenite::tungstenite::Error::Http(response)
        if response.status().as_u16() == 403)
    );
    server.abort();

    assert!(Horizon::new().serve("127.0.0.1:0").await.is_err());
    assert!(Horizon::new()
        .serve_with_queue_manager(dormant_queue().await, "127.0.0.1:0")
        .await
        .is_err());
}

#[tokio::test]
async fn mutations_need_identity_intent_and_a_matching_origin() {
    let app = routes_with_gate(AppState::new(Horizon::new(), dormant_queue().await), gate());
    let route = "/horizon/api/failed/retry-all";

    let valid = |operator| {
        let mut req = request("POST", route, operator);
        authorize_write(&mut req);
        req
    };
    let mut bad_origin = valid(true);
    bad_origin
        .headers_mut()
        .insert(header::ORIGIN, "https://other.example".parse().unwrap());
    let mut duplicate_origin = valid(true);
    duplicate_origin
        .headers_mut()
        .append(header::ORIGIN, ORIGIN.parse().unwrap());
    for req in [
        valid(false),
        request("POST", route, true),
        bad_origin,
        duplicate_origin,
    ] {
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    assert_eq!(
        app.clone().oneshot(valid(true)).await.unwrap().status(),
        StatusCode::NOT_IMPLEMENTED,
    );
    let mut non_browser = valid(true);
    non_browser.headers_mut().remove(header::ORIGIN);
    assert_eq!(
        app.oneshot(non_browser).await.unwrap().status(),
        StatusCode::NOT_IMPLEMENTED,
    );

    let gate_without_browser_origin = LegacyGate::new(|_| true);
    let app = routes_with_gate(
        AppState::new(Horizon::new(), dormant_queue().await),
        gate_without_browser_origin,
    );
    let response = app.oneshot(valid(true)).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!response
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    assert!(LegacyGate::new(|_| true)
        .with_browser_origin("https://dashboard.example/path")
        .is_err());
}

#[tokio::test]
async fn dashboard_only_returns_metadata_and_skips_disabled_routes() {
    let horizon = Horizon::new();
    horizon
        .record_failed_job(rf_horizon::FailedJob::new(
            "reports",
            "Report",
            "private-payload",
            "private-failure",
        ))
        .await;
    let app = Dashboard::new(horizon).router_with_gate(gate());
    let response = app
        .clone()
        .oneshot(request("GET", "/api/failed-jobs", true))
        .await
        .unwrap();
    let body = body_json(response).await;
    let job = &body["failed_jobs"][0];
    assert_eq!(job["job_name"], "Report");
    assert!(job.get("payload").is_none());
    assert!(job.get("exception").is_none());

    let page = app.oneshot(request("GET", "/", true)).await.unwrap();
    let text =
        String::from_utf8(to_bytes(page.into_body(), 64_000).await.unwrap().to_vec()).unwrap();
    assert!(text.contains("textContent"));
    assert!(!text.contains("innerHTML"));

    let disabled = Horizon::builder().enable_dashboard(false).build();
    let app = Dashboard::new(disabled).router_with_gate(gate());
    assert_eq!(
        app.oneshot(request("GET", "/", true))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn queue_connection_errors_are_reported_without_backend_errors() {
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    let manager = QueueManager::new(&format!("redis://{address}/0"))
        .await
        .unwrap();
    let app = routes_with_gate(AppState::new(Horizon::new(), manager), gate());
    drop(reserved);
    let response = timeout(
        Duration::from_secs(3),
        app.oneshot(request("GET", "/horizon/api/stats", true)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_json(response).await,
        json!({ "error": "Queue backend unavailable" })
    );
}

#[tokio::test]
async fn job_pages_validate_queue_and_bounds_before_redis() {
    let app = routes_with_gate(AppState::new(Horizon::new(), dormant_queue().await), gate());
    let overflow = format!("/horizon/api/jobs?page={}&per_page=100", usize::MAX);
    for (path, expected) in [
        ("/horizon/api/jobs?queue=hidden", StatusCode::NOT_FOUND),
        ("/horizon/api/jobs?per_page=0", StatusCode::BAD_REQUEST),
        ("/horizon/api/jobs?per_page=101", StatusCode::BAD_REQUEST),
        (
            "/horizon/api/jobs?status=completed",
            StatusCode::BAD_REQUEST,
        ),
        (
            "/horizon/api/jobs?search=private-query",
            StatusCode::BAD_REQUEST,
        ),
        ("/horizon/api/failed?page=0", StatusCode::BAD_REQUEST),
        (&overflow, StatusCode::BAD_REQUEST),
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{path}");
        assert!(!body_json(response)
            .await
            .to_string()
            .contains("private-query"));
    }
}

#[tokio::test]
async fn history_and_worker_views_only_expose_recorded_monitored_metadata() {
    let queues = dormant_queue().await;
    let app = routes_with_gate(AppState::new(Horizon::new(), queues.clone()), gate());
    for path in [
        "/horizon/api/metrics",
        "/horizon/api/jobs/recent",
        "/horizon/api/jobs/completed",
        "/horizon/api/jobs/recorded",
        "/horizon/api/workers",
        "/horizon/api/monitoring",
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
        assert!(body_json(response).await["error"]
            .as_str()
            .unwrap()
            .contains("configured"));
    }

    let horizon = Horizon::builder().queue_manager(queues.clone()).build();
    let collector = horizon.collector().unwrap();
    collector
        .record_job_start("retried", "default", "Report")
        .await;
    collector
        .record_job_failure("retried", "default", "private-failure")
        .await;
    collector
        .record_job_start("retried", "default", "Report")
        .await;
    collector
        .record_job_success("retried", "default", 50.0)
        .await;
    collector
        .record_job_start("unmonitored", "private-queue", "private-job")
        .await;
    collector
        .record_job_success("unmonitored", "private-queue", 20.0)
        .await;
    collector.register_worker("report-worker", "default").await;
    collector
        .update_worker_status("report-worker", Some("private-job-name".into()))
        .await;
    collector
        .register_worker("private-worker", "private-queue")
        .await;
    let app = routes_with_gate(AppState::new(horizon, queues), gate());
    for (path, expected_count) in [
        ("/horizon/api/jobs/recent", 2),
        ("/horizon/api/jobs/completed", 1),
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["jobs"].as_array().unwrap().len(), expected_count);
        assert_eq!(body["jobs"][0]["status"], "Completed");
        assert!(!body.to_string().contains("private-"));
    }
    let response = app
        .clone()
        .oneshot(request("GET", "/horizon/api/jobs/retried", true))
        .await
        .unwrap();
    assert_eq!(body_json(response).await["status"], "Completed");
    let response = app
        .clone()
        .oneshot(request("GET", "/horizon/api/jobs/unmonitored", true))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = app
        .clone()
        .oneshot(request("GET", "/horizon/api/workers", true))
        .await
        .unwrap();
    let body = body_json(response).await;
    assert_eq!(body["workers"].as_array().unwrap().len(), 1);
    assert_eq!(body["workers"][0]["status"], "processing");
    assert!(!body.to_string().contains("private-"));

    let response = app
        .oneshot(request("GET", "/horizon/api/metrics", true))
        .await
        .unwrap();
    let body = body_json(response).await;
    assert_eq!(body["metrics"]["default"]["jobs_processed"], 1);
    assert_eq!(body["metrics"]["default"]["jobs_failed"], 1);
    assert_eq!(body["metrics"]["default"]["jobs_processing"], 1);
    assert_eq!(body["metrics"]["default"]["throughput_per_minute"], 1.0);
    assert_eq!(
        body["metrics"]["default"]["average_processing_time_ms"],
        50.0
    );
    assert!(body["metrics"]["default"].get("jobs_pending").is_none());
    assert!(body["metrics"].get("private-queue").is_none());
}

fn payload() -> JobPayload {
    JobPayload {
        id: Uuid::new_v4(),
        queue: "default".into(),
        job_type: "example::GenerateReport".into(),
        data: json!({ "message": "private-payload" }),
        attempt: 1,
        max_attempts: 3,
        dispatched_at: jiff::Timestamp::now(),
        available_at: jiff::Timestamp::now(),
        backoff_seconds: 0,
    }
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_LEGACY_REDIS_URL pointing to an empty disposable loopback Redis database"]
async fn redis_drives_authorized_http_and_websocket_without_leaking_jobs() {
    let url = std::env::var("RF_HORIZON_TEST_LEGACY_REDIS_URL").unwrap();
    let client = redis::Client::open(url.as_str()).unwrap();
    assert!(
        matches!(&client.get_connection_info().addr, redis::ConnectionAddr::Tcp(host, _)
        if host.parse::<IpAddr>().is_ok_and(|address| address.is_loopback()))
    );
    let mut redis = client.get_multiplexed_async_connection().await.unwrap();
    let keys: usize = redis::cmd("DBSIZE").query_async(&mut redis).await.unwrap();
    assert_eq!(keys, 0, "use an empty disposable Redis database");

    let manager = QueueManager::new(&url).await.unwrap();
    let failed = payload();
    manager
        .add_failed_job(failed.clone(), "private-failure".into())
        .await
        .unwrap();
    let ready = payload();
    manager.push_raw("default", ready.clone()).await.unwrap();
    let app = routes_with_gate(AppState::new(Horizon::new(), manager.clone()), gate());
    let server_app = app.clone().layer(middleware::from_fn(
        |mut req: Request, next: Next| async move {
            if req.headers().contains_key("x-fixture-operator") {
                req.extensions_mut().insert(Operator);
            }
            next.run(req).await
        },
    ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, server_app).into_future());

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(
        format!("GET /horizon/api/failed HTTP/1.1\r\nHost: {addr}\r\nX-Fixture-Operator: 1\r\nConnection: close\r\n\r\n").as_bytes()
    ).await.unwrap();
    let mut response = String::new();
    timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(response.starts_with("HTTP/1.1 200 "));
    let (_, body) = response.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(body["total"], 1);
    assert_eq!(body["jobs"][0]["id"], failed.id.to_string());
    assert!(body["jobs"][0].get("payload").is_none());
    assert!(body["jobs"][0].get("error").is_none());
    assert!(!response.contains("private-"));

    let mut denied = format!("ws://{addr}/horizon/ws")
        .into_client_request()
        .unwrap();
    denied
        .headers_mut()
        .insert("x-fixture-operator", "1".parse().unwrap());
    denied
        .headers_mut()
        .insert("origin", "https://other.example".parse().unwrap());
    let denied = connect_async(denied).await.unwrap_err();
    assert!(
        matches!(denied, tokio_tungstenite::tungstenite::Error::Http(response)
        if response.status().as_u16() == 403)
    );

    let mut upgrade = format!("ws://{addr}/horizon/ws")
        .into_client_request()
        .unwrap();
    upgrade
        .headers_mut()
        .insert("x-fixture-operator", "1".parse().unwrap());
    upgrade
        .headers_mut()
        .insert("origin", ORIGIN.parse().unwrap());
    let (mut ws, _) = connect_async(upgrade).await.unwrap();
    let frame = timeout(Duration::from_secs(3), ws.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let message: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(message["type"], "queues");
    assert_eq!(message["data"]["jobs_pending"], 1);
    assert!(message["data"].get("jobs_processing").is_none());
    assert!(!frame.to_string().contains("private-"));
    ws.close(None).await.unwrap();

    let retry = format!("/horizon/api/failed/{}/retry", failed.id);
    let forbidden = app
        .clone()
        .oneshot(request("POST", &retry, true))
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(manager.failed_jobs().await.unwrap().len(), 1);
    let mut retry_request = request("POST", &retry, true);
    authorize_write(&mut retry_request);
    let response = app.clone().oneshot(retry_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(manager.size("default").await.unwrap(), 2);
    assert!(manager.failed_jobs().await.unwrap().is_empty());

    let missing = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/horizon/api/failed/{}", failed.id),
            true,
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let extra = payload();
    manager
        .add_failed_job(extra.clone(), "private-failure".into())
        .await
        .unwrap();
    let mut batch = request("POST", "/horizon/api/failed/batch-retry", true);
    authorize_write(&mut batch);
    batch
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    *batch.body_mut() = Body::from(json!({ "job_ids": [extra.id, failed.id] }).to_string());
    let response = app.clone().oneshot(batch).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({ "success": false, "retried": 1, "errors": 1 })
    );
    assert_eq!(manager.size("default").await.unwrap(), 3);

    for (path, id) in [
        ("/horizon/api/jobs?queue=default&per_page=1", ready.id),
        (
            "/horizon/api/jobs/pending?queue=default&page=2&per_page=1",
            failed.id,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response).await;
        assert_eq!(page["total"], 3);
        assert_eq!(page["total_pages"], 3);
        assert_eq!(page["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(page["jobs"][0]["id"], id.to_string());
        assert_eq!(page["jobs"][0]["status"], "ready");
        assert!(page["jobs"][0].get("payload").is_none());
        assert!(page["jobs"][0].get("data").is_none());
        assert!(!page.to_string().contains("private-"));
    }
    let response = app
        .clone()
        .oneshot(request("GET", "/horizon/api/workload", true))
        .await
        .unwrap();
    assert_eq!(body_json(response).await["jobs_pending"], 3);

    let forgotten = payload();
    manager
        .add_failed_job(forgotten.clone(), "private-failure".into())
        .await
        .unwrap();
    let mut forget = request(
        "DELETE",
        &format!("/horizon/api/failed/{}", forgotten.id),
        true,
    );
    authorize_write(&mut forget);
    assert_eq!(
        app.clone().oneshot(forget).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert!(manager.failed_jobs().await.unwrap().is_empty());

    let forgotten = payload();
    manager
        .add_failed_job(forgotten.clone(), "private-failure".into())
        .await
        .unwrap();
    let mut batch = request("DELETE", "/horizon/api/failed/batch-delete", true);
    authorize_write(&mut batch);
    batch
        .headers_mut()
        .insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
    *batch.body_mut() = Body::from(json!({ "job_ids": [forgotten.id, failed.id] }).to_string());
    let response = app.clone().oneshot(batch).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await,
        json!({ "success": false, "deleted": 1, "errors": 1 })
    );

    let first_failed = payload();
    let second_failed = payload();
    for failed in [first_failed.clone(), second_failed.clone()] {
        manager
            .add_failed_job(failed, "private-failure".into())
            .await
            .unwrap();
    }
    for (path, expected) in [
        ("/horizon/api/failed?per_page=1", Some(first_failed.id)),
        (
            "/horizon/api/failed?page=2&per_page=1",
            Some(second_failed.id),
        ),
        ("/horizon/api/failed?page=3&per_page=1", None),
    ] {
        let response = app
            .clone()
            .oneshot(request("GET", path, true))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let page = body_json(response).await;
        assert_eq!(page["total"], 2);
        assert_eq!(page["total_pages"], 2);
        assert!(!page.to_string().contains("private-"));
        match expected {
            Some(id) => assert_eq!(page["jobs"][0]["id"], id.to_string()),
            None => assert_eq!(page["jobs"], json!([])),
        }
    }

    let mut flush = request("DELETE", "/horizon/api/failed", true);
    authorize_write(&mut flush);
    assert_eq!(
        app.oneshot(flush).await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert!(manager.failed_jobs().await.unwrap().is_empty());
    server.abort();
}
