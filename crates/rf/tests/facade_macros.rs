use axum::{http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use rf::{
    background::queue::{Job as QueueJob, MemoryQueue, Queue, QueueError, WorkOutcome, Worker},
    prelude::serde_json::{json, Value},
    web::{
        sessions::{SessionConfig, SessionMiddleware},
        CsrfMiddleware,
    },
    Application, Jobs, Route,
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

rf::job! {
    RecordMessage(message: String) {
        if self.message == "fail" {
            return Err(std::io::Error::other("fixture job error").into());
        }
        Ok(())
    }

    queue = "fixture-jobs",
    retries = 2,
    timeout = 7,
    backoff = [1, 5, 10],
}

rf::job! {
    FixedBackoff() { Ok(()) }
    backoff = 7,
}

async fn exchange(
    address: std::net::SocketAddr,
    target: &str,
    headers: &str,
) -> (u16, String, String) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut socket = TcpStream::connect(address).await.unwrap();
        let request = format!(
            "GET {target} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\n{headers}\r\n"
        );
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, headers.to_owned(), body.to_owned())
    })
    .await
    .unwrap()
}

fn header<'a>(headers: &'a str, sought: &str) -> Option<&'a str> {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find_map(|(key, value)| key.eq_ignore_ascii_case(sought).then(|| value.trim()))
}

async fn snapshot() -> Json<Value> {
    Json(json!({
        "count": rf::session!("count", 0),
        "notice": rf::session!("notice"),
        "contains": rf::session!(has: "count"),
        "all": rf::session!(all),
    }))
}

async fn set_and_back() -> Result<impl IntoResponse, StatusCode> {
    rf::session!(set: "count", 17).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    // Sequence-valued JSON map keys cannot be serialized.
    let bad = HashMap::from([(vec![1, 2], true)]);
    assert!(rf::session!(set: "count", bad).is_err());
    Ok(rf::back!("/fallback").with("notice", "saved"))
}

#[tokio::test]
async fn facade_macros_serialize_sessions_and_redirect_safely_over_http() {
    Route::get("/users/{id}", "facade-macros@show")
        .name("fixture.show")
        .register();
    let router = Router::new()
        .route("/snapshot", get(snapshot))
        .route("/back", get(set_and_back))
        .route(
            "/invalid-fallback",
            get(|| async { rf::back!("//foreign.example") }),
        )
        .route(
            "/named",
            get(|| async { rf::redirect!(route: "fixture.show", id = "a/b") }),
        )
        .route(
            "/missing-route",
            get(|| async { rf::redirect!(route: "fixture.absent") }),
        )
        .route(
            "/missing-parameter",
            get(|| async { rf::redirect!(route: "fixture.show") }),
        )
        .route(
            "/unsafe",
            get(|| async { rf::redirect!("/{}", "/foreign.example") }),
        )
        .route(
            "/flash",
            get(|| async {
                rf::session!(flash: "notice", "explicit flash").unwrap();
                rf::session!(forget: "count");
                rf::redirect!("/snapshot")
            }),
        );
    let sessions = SessionMiddleware::memory(
        SessionConfig::new().cookie_name("facade_fixture"),
        Duration::from_secs(120),
    )
    .unwrap();
    let app = Application::from_router(router).with_web_sessions(sessions, CsrfMiddleware::new());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server =
        tokio::spawn(async move { axum::serve(listener, app.into_router()).await.unwrap() });

    let (_, initial, _) = exchange(address, "/snapshot", "").await;
    let cookie = header(&initial, "Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let scope = format!("Cookie: {cookie}\r\n");
    let referer = format!("{scope}Referer: http://{address}/from?sort=latest\r\n");
    let (status, redirected, _) = exchange(address, "/back", &referer).await;
    assert_eq!(status, 302);
    assert_eq!(header(&redirected, "Location"), Some("/from?sort=latest"));
    assert!(header(&redirected, "x-flash-notice").is_none());

    let (_, _, snapshot) = exchange(address, "/snapshot", &scope).await;
    let snapshot: Value = rf::prelude::serde_json::from_str(&snapshot).unwrap();
    assert_eq!(snapshot["all"]["count"], 17);
    assert_eq!(snapshot["notice"], "saved");
    assert_eq!(snapshot["contains"], true);

    let (_, _, other) = exchange(address, "/snapshot", "").await;
    let other: Value = rf::prelude::serde_json::from_str(&other).unwrap();
    assert_eq!(other["count"], 0);
    assert!(other["notice"].is_null());
    let (_, _, later) = exchange(address, "/snapshot", &scope).await;
    let later: Value = rf::prelude::serde_json::from_str(&later).unwrap();
    assert_eq!(later["count"], 17);
    assert!(later["notice"].is_null());

    for input in [
        "https://foreign.example/path",
        "//foreign.example",
        "/\\foreign.example",
    ] {
        let (status, headers, _) =
            exchange(address, "/back", &format!("Referer: {input}\r\n")).await;
        assert_eq!(status, 302);
        assert_eq!(header(&headers, "Location"), Some("/fallback"));
    }
    for (path, expected) in [
        ("/invalid-fallback", 400),
        ("/unsafe", 400),
        ("/missing-route", 404),
        ("/missing-parameter", 400),
    ] {
        let (status, headers, _) = exchange(address, path, "").await;
        assert_eq!(status, expected, "{path}");
        assert!(header(&headers, "Location").is_none());
    }
    let (status, headers, _) = exchange(address, "/named", "").await;
    assert_eq!(status, 302);
    assert_eq!(header(&headers, "Location"), Some("/users/a%2Fb"));

    let (status, _, _) = exchange(address, "/flash", &scope).await;
    assert_eq!(status, 302);
    let (_, _, after_flash) = exchange(address, "/snapshot", &scope).await;
    let after_flash: Value = rf::prelude::serde_json::from_str(&after_flash).unwrap();
    assert_eq!(after_flash["notice"], "explicit flash");
    assert_eq!(after_flash["count"], 0);
    server.abort();
}

#[tokio::test]
async fn facade_job_macro_dispatches_through_the_real_queue_and_preserves_failure() {
    let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
    Jobs::set_queue(queue.clone());

    let job = RecordMessage::new("hello".into());
    assert_eq!(job.job_type(), "RecordMessage");
    assert_eq!(job.max_retries(), 2);
    assert_eq!(job.timeout(), Duration::from_secs(7));
    assert_eq!(job.queue(), "fixture-jobs");
    assert_eq!(job.backoff(), [1, 5, 10]);
    assert_eq!(FixedBackoff::new().backoff(), [7]);
    let id = job.dispatch().await.unwrap();
    let queued = queue.reserve("fixture-jobs").await.unwrap().unwrap();
    assert_eq!(queued.id, id);
    let payload: Value = rf::prelude::serde_json::from_slice(&queued.data).unwrap();
    assert_eq!(payload["message"], "hello");
    assert_eq!(queued.timeout_secs, 7);
    assert_eq!(queued.max_retries, 2);
    assert_eq!(queued.backoff_secs, [1, 5, 10]);
    assert_eq!(queued.retry_backoff(5), Some(Duration::from_secs(10)));
    queue.complete(&queued.id).await.unwrap();
    let failed_id = RecordMessage::new("fail".into()).dispatch().await.unwrap();
    let worker = Worker::new(queue.clone())
        .queues(vec!["fixture-jobs".into()])
        .register::<RecordMessage>();
    let started = std::time::Instant::now();
    assert_eq!(
        worker.work_once_outcome().await.unwrap(),
        Some(WorkOutcome::Retried),
    );
    let retried = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(metadata) = queue.reserve("fixture-jobs").await.unwrap() {
                break metadata;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(retried.id, failed_id);
    assert_eq!(retried.backoff_secs, [1, 5, 10]);
    assert!(retried
        .last_error
        .as_ref()
        .unwrap()
        .contains("fixture job error"));
    queue.complete(&retried.id).await.unwrap();

    assert!(matches!(
        RecordMessage::new("fail".into()).handle().await,
        Err(QueueError::JobFailed(error)) if error == "fixture job error"
    ));
}
