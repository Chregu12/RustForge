#![cfg(feature = "server")]
use axum::{
    body::Body,
    http::{Request, StatusCode},
    routing::get,
    Extension, Json, Router,
};
use rf_cache::Cache;
use rf_octane::{Action, Control, Octane, Options, Worker};
use serde_json::{json, Value};
use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};
use tokio::{net::TcpListener, sync::Notify, time::timeout};
use tower::ServiceExt;

fn config() -> Options {
    Options {
        workers: 2,
        max_requests: 2,
        task_workers: 2,
        max_in_flight: 8,
        drain_ms: 3000,
        ..Default::default()
    }
}
async fn identity(Extension(worker): Extension<Worker>) -> Json<Value> {
    Json(json!([worker.slot, worker.generation, worker.serial]))
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keepalive_requests_rotate_real_routers_and_reload_atomically() {
    let fail = Arc::new(AtomicBool::new(false));
    let broken = fail.clone();
    let server = Octane::boot(config(), move |w| {
        let reject = broken.load(SeqCst) && w.slot == 1;
        async move {
            if reject {
                anyhow::bail!("factory rejected its second worker");
            }
            Ok(Router::new().route("/worker", get(identity)))
        }
    })
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let running = server.clone();
    let thread = tokio::spawn(async move { running.serve(listener).await });
    let client = client();
    let request = || async {
        client
            .get(format!("http://{addr}/worker"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    let mut ids = Vec::new();
    for _ in 0..6 {
        ids.push(request().await);
    }
    assert_eq!(
        ids,
        vec![
            json!([0, 1, 1]),
            json!([1, 1, 2]),
            json!([0, 1, 1]),
            json!([1, 1, 2]),
            json!([0, 1, 3]),
            json!([1, 1, 4])
        ]
    );
    assert_eq!(server.status(addr).recycled, 2);
    fail.store(true, SeqCst);
    assert!(server.reload().await.is_err());
    assert_eq!(server.status(addr).generation, 1);
    assert_eq!(server.status(addr).workers[0].serial, 3);
    fail.store(false, SeqCst);
    assert_eq!(server.reload().await.unwrap(), 2);
    assert_eq!(request().await[1], 2);
    assert_eq!(server.status(addr).requests, 7);
    server.stop();
    timeout(Duration::from_secs(4), thread)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
#[tokio::test]
async fn reload_and_stop_keep_current_work_until_it_finishes() {
    let open = Arc::new(Notify::new());
    let complete = Arc::new(Notify::new());
    let (started, release) = (open.clone(), complete.clone());
    let server = Octane::boot(config(), move |_| {
        let (open, complete) = (open.clone(), complete.clone());
        async move {
            let gate = move |Extension(w): Extension<Worker>| async move {
                open.notify_one();
                complete.notified().await;
                w.generation.to_string()
            };
            Ok(Router::new()
                .route("/gate", get(gate))
                .route("/id", get(identity)))
        }
    })
    .await
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let running = server.clone();
    let service = tokio::spawn(async move { running.serve(listener).await });
    let waiting = tokio::spawn(async move {
        client()
            .get(format!("http://{addr}/gate"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap()
    });
    timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    assert_eq!(server.status(addr).in_flight, 1);
    server.reload().await.unwrap();
    let after = client()
        .get(format!("http://{addr}/id"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(after[1], 2);
    server.stop();
    tokio::task::yield_now().await;
    assert!(!service.is_finished());
    release.notify_one();
    assert_eq!(waiting.await.unwrap(), "1");
    timeout(Duration::from_secs(3), service)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
#[tokio::test(start_paused = true)]
async fn admission_and_deadline_cover_response_streams() {
    let server = Octane::boot(
        Options {
            max_execution_ms: 100,
            max_in_flight: 1,
            ..config()
        },
        |_| async {
            Ok(Router::new()
                .route(
                    "/slow",
                    get(|| async {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        "slow"
                    }),
                )
                .route(
                    "/body",
                    get(|| async {
                        Body::from_stream(
                            futures::stream::pending::<Result<String, std::io::Error>>(),
                        )
                    }),
                ))
        },
    )
    .await
    .unwrap();
    let get = |path: &str| {
        server
            .router()
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
    };
    let slow = get("/slow").await.unwrap();
    assert_eq!(slow.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = get("/body").await.unwrap();
    assert_eq!(body.status(), StatusCode::OK);
    assert_eq!(
        get("/slow").await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(axum::body::to_bytes(body.into_body(), 1024).await.is_err());
    let metrics = server.status("127.0.0.1:0".parse().unwrap());
    assert_eq!(
        (metrics.timeouts, metrics.rejected, metrics.in_flight),
        (2, 1, 0)
    );
}
#[tokio::test(start_paused = true)]
async fn tables_cache_ticks_and_tasks_are_shared_only_inside_a_pool() {
    let one = Octane::boot(config(), |_| async { Ok(Router::new()) })
        .await
        .unwrap();
    let other = Octane::boot(config(), |_| async { Ok(Router::new()) })
        .await
        .unwrap();
    let limit = NonZeroUsize::new(1).unwrap();
    let data = one.shared().table::<usize>("visits", limit).unwrap();
    let results = one
        .shared()
        .concurrently(
            (0..12).map(|i| {
                let shared = one.shared().clone();
                async move {
                    let counter = shared.table::<usize>("visits", limit).unwrap();
                    counter
                        .update("home", |n| n.copied().unwrap_or(0) + 1)
                        .unwrap();
                    i
                }
            }),
            None,
        )
        .await;
    let values = results.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(values, (0..12).collect::<Vec<_>>());
    assert_eq!(data.get("home"), Some(12));
    assert!(data.set("other", 13).is_err());
    assert!(one.shared().table::<String>("visits", limit).is_err());
    one.reload().await.unwrap();
    assert_eq!(
        one.shared()
            .table::<usize>("visits", limit)
            .unwrap()
            .get("home"),
        Some(12)
    );
    assert!(other
        .shared()
        .table::<usize>("visits", limit)
        .unwrap()
        .get("home")
        .is_none());
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let refresh = one
        .shared()
        .cache_interval(
            "live".into(),
            Duration::from_secs(2),
            Duration::from_secs(30),
            move || {
                let n = observed.fetch_add(1, SeqCst);
                async move { Ok(n) }
            },
        )
        .unwrap();
    tokio::task::yield_now().await;
    assert_eq!(
        one.shared().cache().get::<usize>("live").await.unwrap(),
        Some(0)
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert_eq!(
        one.shared().cache().get::<usize>("live").await.unwrap(),
        Some(1)
    );
    one.stop();
    tokio::task::yield_now().await;
    assert!(refresh.is_finished());
    assert_eq!(count.load(SeqCst), 2);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_acknowledges_the_correct_pool_and_ignores_a_stale_status() {
    let project = tempfile::tempdir().unwrap();
    let control = Control::project(project.path()).unwrap();
    assert!(control.status().unwrap().is_none());
    let launch = |ctl: Control| {
        tokio::spawn(async move {
            let server = Octane::boot(config(), |_| async {
                Ok(Router::new().route("/id", get(identity)))
            })
            .await
            .unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            server.serve_managed(listener, ctl).await
        })
    };
    let first = launch(control.clone());
    let live = || async {
        timeout(Duration::from_secs(5), async {
            loop {
                if let Some(status) = control.status().unwrap() {
                    return status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    let before = live().await;
    let duplicate = launch(control.clone());
    assert!(timeout(Duration::from_secs(2), duplicate)
        .await
        .unwrap()
        .unwrap()
        .is_err());
    let issue = |action| {
        let copy = control.clone();
        tokio::task::spawn_blocking(move || copy.submit(action, Duration::from_secs(5)))
    };
    let observer_control = control.clone();
    let observer = tokio::spawn(async move {
        // Keep reading status while the server publishes its reload and stop replies.
        let mut poll = tokio::time::interval(Duration::from_millis(2));
        loop {
            poll.tick().await;
            if observer_control.status()?.is_none() {
                return Ok::<(), anyhow::Error>(());
            }
        }
    });
    issue(Action::Reload).await.unwrap().unwrap();
    let current = live().await;
    assert_eq!(current.instance, before.instance);
    assert_eq!(current.generation, 2);
    let response = client()
        .get(format!("http://{}/id", current.listen))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response[1], 2);
    issue(Action::Stop).await.unwrap().unwrap();
    first.await.unwrap().unwrap();
    timeout(Duration::from_secs(2), observer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(control.status().unwrap().is_none());
    assert!(issue(Action::Stop).await.unwrap().is_err());
    let next = launch(control.clone());
    assert_ne!(before.instance, live().await.instance);
    issue(Action::Stop).await.unwrap().unwrap();
    next.await.unwrap().unwrap();
}

#[tokio::test]
async fn sockets_time_out_before_headers_and_http2_sees_the_peer() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    use tokio::io::AsyncReadExt;
    let server =
        Octane::boot(
            Options {
                max_connections: 1,
                header_timeout_ms: 500,
                ..config()
            },
            |_| async {
                Ok(Router::new().route(
                    "/",
                    get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                        peer.ip().to_string()
                    }),
                ))
            },
        )
        .await
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let running = server.clone();
    let task = tokio::spawn(async move { running.serve(listener).await });
    let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
    timeout(Duration::from_secs(1), async {
        while server.status(addr).connections != 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let mut over = tokio::net::TcpStream::connect(addr).await.unwrap();
    let closed = timeout(Duration::from_secs(2), over.read_u8())
        .await
        .unwrap();
    assert!(closed.is_err());
    assert!(timeout(Duration::from_secs(3), idle.read_u8())
        .await
        .unwrap()
        .is_err());
    let status = server.status(addr);
    assert_eq!(
        (status.connections, status.rejected, status.timeouts),
        (0, 1, 1)
    );
    let response = reqwest::Client::builder()
        .http2_prior_knowledge()
        .timeout(Duration::from_secs(4))
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.version(), reqwest::Version::HTTP_2);
    assert_eq!(response.text().await.unwrap(), "127.0.0.1");
    server.stop();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn drain_deadline_cancels_outstanding_handlers_on_both_protocols() {
    for http2 in [false, true] {
        let started = Arc::new(Notify::new());
        let waiting = started.clone();
        let server = Octane::boot(
            Options {
                drain_ms: 60,
                max_execution_ms: 0,
                ..config()
            },
            move |_| {
                let hello = started.clone();
                async move {
                    Ok(Router::new().route(
                        "/hang",
                        get(move || async move {
                            hello.notify_one();
                            std::future::pending::<String>().await
                        }),
                    ))
                }
            },
        )
        .await
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let running = server.clone();
        let task = tokio::spawn(async move { running.serve(listener).await });
        let builder = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5));
        let agent = if http2 {
            builder.http2_prior_knowledge()
        } else {
            builder.http1_only()
        }
        .build()
        .unwrap();
        let client =
            tokio::spawn(async move { agent.get(format!("http://{addr}/hang")).send().await });
        timeout(Duration::from_secs(3), waiting.notified())
            .await
            .unwrap();
        assert_eq!(server.status(addr).in_flight, 1);
        server.stop();
        let result = timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(result.unwrap_err().to_string().contains("drain deadline"));
        timeout(Duration::from_secs(1), async {
            while server.status(addr).in_flight != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("request leak on http2={http2}"));
        assert_eq!(server.status(addr).connections, 0);
        assert!(client.await.unwrap().is_err());
    }
}
