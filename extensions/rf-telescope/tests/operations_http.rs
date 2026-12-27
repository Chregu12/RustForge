use axum::{http::StatusCode, routing::get, Router};
use jiff::SignedDuration;
use rf_telescope::{telescope_layer, Dashboard, Entry, EntryType, Telescope};
use serde_json::{json, Value};
use uuid::Uuid;

async fn service(telescope: Telescope) -> (String, tokio::task::JoinHandle<()>) {
    let dashboard = Dashboard::new(telescope.clone()).authorized(|request| {
        request
            .headers()
            .get("authorization")
            .is_some_and(|value| value == "Bearer fixture-operator")
            || request
                .headers()
                .get("cookie")
                .is_some_and(|value| value == "rf_fixture_operator=ok")
    });
    service_with_dashboard(telescope, dashboard).await
}

async fn service_with_dashboard(
    telescope: Telescope,
    dashboard: Router,
) -> (String, tokio::task::JoinHandle<()>) {
    let app = Router::new()
        .route("/payments/{id}", get(|| async { StatusCode::BAD_GATEWAY }))
        .layer(telescope_layer(telescope))
        .route(
            "/fixture-sign-in",
            get(|| async {
                (
                    [(
                        axum::http::header::SET_COOKIE,
                        "rf_fixture_operator=ok; Path=/ops; SameSite=Strict; HttpOnly",
                    )],
                    axum::response::Redirect::to("/ops"),
                )
            }),
        )
        .nest("/ops", dashboard);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, task)
}

#[tokio::test]
async fn authorized_telescope_and_pulse_survive_restart_with_redaction_and_retention() {
    let directory = std::env::temp_dir().join(format!("telescope-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let database = directory.join("operator history.sqlite");
    let open = |hours| {
        Telescope::new()
            .enabled_in_production(true)
            .watch_requests()
            .retention_hours(hours)
            .with_sqlite(&database)
    };
    let telescope = open(3).await.unwrap();
    let store = telescope.storage();
    let mut expired = Entry::new(EntryType::Cache, json!({"operation":"hit"}));
    expired.created_at -= SignedDuration::from_hours(2);
    store.try_store(expired.clone()).await.unwrap();
    assert!(store.try_get(&expired.id).await.unwrap().is_some());
    let job = Entry::new(
        EntryType::Job,
        json!({
            "job_name":"payments", "status":"failed", "duration_ms":1200,
            "payload":{"password":"private-fixture"}, "nested":{"api-key":"private-fixture"}
        }),
    )
    .with_tag("operations");
    store.try_store(job.clone()).await.unwrap();
    let (base, server) = service(telescope).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("{base}/payments/secret-id?token=private-fixture"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    for path in ["/ops", "/ops/api/entries", "/ops/api/pulse"] {
        assert_eq!(
            client
                .get(format!("{base}{path}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
    }
    server.abort();
    let _ = server.await;

    let restarted = open(1).await.unwrap();
    assert!(restarted
        .storage()
        .try_get(&expired.id)
        .await
        .unwrap()
        .is_none());
    let (base, server) = service(restarted).await;
    let get = |path: String| {
        client
            .get(format!("{base}/ops{path}"))
            .bearer_auth("fixture-operator")
    };
    let dashboard = get("".into()).send().await.unwrap();
    assert!(dashboard
        .text()
        .await
        .unwrap()
        .contains("/ops/dashboard.js"));
    assert_eq!(
        get("/dashboard.js".into()).send().await.unwrap().status(),
        StatusCode::OK
    );
    let response = get("/api/entries?tag=operations".into())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let results: Value = response.json().await.unwrap();
    assert_eq!(results["total"], 1);
    assert_eq!(results["entries"][0]["id"], job.id);
    let job: Value = get(format!("/api/entry/{}", job.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(job["content"]["payload"].is_null());
    assert!(job["content"]["nested"]["api-key"].is_null());
    let requests: Value = get("/api/requests".into())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requests["requests"][0]["content"]["path"], "/payments/{id}");
    assert!(!requests.to_string().contains("private-fixture"));
    let pulse: Value = get("/api/pulse?hours=1".into())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pulse["groups"]["requests"]["failures"], 1);
    assert_eq!(pulse["groups"]["jobs"]["failures"], 1);
    assert_eq!(pulse["groups"]["jobs"]["slow"], 1);
    assert!(pulse["groups"].get("cache").is_none());
    server.abort();
    let _ = server.await;
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
#[ignore = "requires RF_TELESCOPE_TEST_CHROME pointing to a Chrome executable"]
async fn chrome_loads_authorized_history_and_pulse() {
    let app = Telescope::new().enabled_in_production(true);
    app.storage()
        .try_store(Entry::new(
            EntryType::Job,
            json!({
                "job_name":"browser-fixture","status":"failed","duration_ms":1200
            }),
        ))
        .await
        .unwrap();
    let (url, server) = service(app).await;
    let html = browser_dashboard(url, browser_executable()).await;
    server.abort();
    assert!(html.contains("1 entries"), "{html}");
    assert!(html.contains("<td>jobs</td>"), "{html}");
    assert!(html.contains("<td>1200.0</td>"), "{html}");
}

#[tokio::test]
#[ignore = "requires RF_TELESCOPE_TEST_CHROME pointing to a Chrome executable"]
async fn chrome_loads_the_restricted_watcher_inventory_without_pulse() {
    let telescope = Telescope::new().enabled_in_production(true);
    telescope
        .storage()
        .try_store(Entry::new(EntryType::Log, json!({"level":"WARN"})))
        .await
        .unwrap();
    telescope
        .storage()
        .try_store(Entry::new(EntryType::Dump, json!({"kind":"object"})))
        .await
        .unwrap();
    let dashboard =
        Dashboard::new(telescope.clone()).authorized_types(vec![EntryType::Log], |request| {
            request
                .headers()
                .get("cookie")
                .is_some_and(|value| value == "rf_fixture_operator=ok")
        });
    let (url, task) = service_with_dashboard(telescope, dashboard).await;
    let html = browser_dashboard(url, browser_executable()).await;
    task.abort();
    assert!(html.contains("1 entries"), "{html}");
    assert!(html.contains("<option>logs</option>"), "{html}");
    assert!(!html.contains("<option>dumps</option>"), "{html}");
    assert!(!html.contains(r#"id="pulse""#), "{html}");
}

fn browser_executable() -> std::ffi::OsString {
    std::env::var_os("RF_TELESCOPE_TEST_CHROME").unwrap()
}

async fn browser_dashboard(url: String, browser: std::ffi::OsString) -> String {
    let directory = std::env::temp_dir().join(format!("telescope-browser-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let mut command = tokio::process::Command::new(browser);
    command
        .args([
            "--headless",
            "--disable-gpu",
            "--disable-background-networking",
            "--disable-component-update",
            "--no-first-run",
            "--no-default-browser-check",
            "--proxy-server=http://127.0.0.1:1",
            "--proxy-bypass-list=127.0.0.1",
            "--virtual-time-budget=5000",
            "--dump-dom",
        ])
        .arg(format!("--user-data-dir={}", directory.display()))
        .arg(format!("{url}/fixture-sign-in"))
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), command.output()).await;
    let _ = std::fs::remove_dir_all(directory);
    let output = output
        .expect("Chrome fixture did not exit within 20 seconds")
        .unwrap();
    assert!(
        output.status.success(),
        "Chrome failed to load the isolated fixture"
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(feature = "distributed-pulse")]
#[tokio::test]
#[ignore = "requires RF_PULSE_TEST_POSTGRES_URL pointing to a disposable PostgreSQL database"]
async fn shared_pulse_aggregates_two_running_applications_and_prunes_persisted_samples() {
    use rf_telescope::pulse::{Measurement, Pulse, Recorder};
    use sqlx::postgres::PgPoolOptions;
    use std::time::Duration as Interval;
    use tokio::{sync::oneshot, time::timeout};

    let url = std::env::var("RF_PULSE_TEST_POSTGRES_URL").unwrap();
    let pool = PgPoolOptions::new().connect(&url).await.unwrap();
    let other_pool = PgPoolOptions::new().connect(&url).await.unwrap();
    let pulse_a = Pulse::connect(pool.clone(), "west").await.unwrap();
    let pulse_b = Pulse::connect(other_pool, "east")
        .await
        .unwrap()
        .sample_rate(Recorder::Exceptions, 0.0)
        .unwrap();
    let setup = |pulse| {
        Telescope::new()
            .enabled_in_production(true)
            .watch_requests()
            .with_distributed_pulse(pulse)
            .retention_hours(24)
    };
    let a = setup(pulse_a.clone());
    let b = setup(pulse_b.clone());
    let (endpoint_a, server_a) = service(a.clone()).await;
    let (endpoint_b, server_b) = service(b.clone()).await;
    let client = reqwest::Client::new();
    for (pulse, endpoint) in [(&pulse_a, &endpoint_a), (&pulse_b, &endpoint_b)] {
        let result = pulse
            .measure_outbound("payments-test", async {
                client
                    .get(format!(
                        "{endpoint}/payments/private-fixture?secret=private-fixture"
                    ))
                    .send()
                    .await?
                    .error_for_status()
            })
            .await;
        assert_eq!(result.unwrap_err().status(), Some(StatusCode::BAD_GATEWAY));
    }
    b.storage().try_store(Entry::new(EntryType::Query, json!({
        "connection": "main", "duration_ms": 2500, "is_slow": true, "sql": "private-fixture",
    }))).await.unwrap();
    pulse_b
        .try_record(Recorder::Exceptions, "application", Measurement::default())
        .await
        .unwrap();
    assert!(pulse_b
        .try_record(Recorder::Requests, "a?token=secret", Measurement::default())
        .await
        .is_err());

    let (stop_a, signal_a) = oneshot::channel();
    let (stop_b, signal_b) = oneshot::channel();
    let sampler_a = tokio::spawn(async move {
        pulse_a
            .run_server_sampler(Interval::from_secs(1), async {
                let _ = signal_a.await;
            })
            .await
            .unwrap();
    });
    let sampler_b = tokio::spawn(async move {
        pulse_b
            .run_server_sampler(Interval::from_secs(1), async {
                let _ = signal_b.await;
            })
            .await
            .unwrap();
    });
    let dashboard = format!("{endpoint_a}/ops/api/pulse?hours=1");
    assert_eq!(
        client.get(&dashboard).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let snapshot = timeout(Interval::from_secs(8), async {
        loop {
            let snapshot: Value = client
                .get(&dashboard)
                .bearer_auth("fixture-operator")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if snapshot["servers"].as_array().unwrap().len() == 2 {
                break snapshot;
            }
            tokio::time::sleep(Interval::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    for (node, server) in ["east", "west"]
        .into_iter()
        .zip(snapshot["servers"].as_array().unwrap())
    {
        assert_eq!(server["node"], node);
        assert!(server["total_memory_bytes"].as_i64().unwrap() > 0);
        assert!(server["cpu_percent"].as_f64().unwrap() >= 0.0);
    }
    assert_eq!(snapshot["groups"]["requests"]["count"], 2.0);
    assert_eq!(snapshot["groups"]["requests"]["failures"], 2.0);
    assert_eq!(snapshot["groups"]["outbound_requests"]["count"], 2.0);
    assert_eq!(snapshot["groups"]["queries"]["slow"], 1.0);
    assert!(snapshot["groups"]["exceptions"].is_null());
    assert_eq!(snapshot["top_requests"][0][0], "/payments/{id}");
    assert!(!snapshot.to_string().contains("private-fixture"));
    if let Some(browser) = std::env::var_os("RF_TELESCOPE_TEST_CHROME") {
        let html = browser_dashboard(endpoint_a, browser).await;
        assert!(html.contains("<td>/payments/{id}</td>"), "{html}");
        assert!(html.contains("<td>west</td>"), "{html}");
        assert!(html.contains("<td>east</td>"), "{html}");
    }
    stop_a.send(()).unwrap();
    stop_b.send(()).unwrap();
    sampler_a.await.unwrap();
    sampler_b.await.unwrap();
    server_a.abort();
    server_b.abort();
    let _ = server_a.await;
    let _ = server_b.await;

    sqlx::query("INSERT INTO rf_pulse_servers VALUES (0,'expired',1,1,2)")
        .execute(&pool)
        .await
        .unwrap();
    let reopened = Pulse::connect(
        PgPoolOptions::new().connect(&url).await.unwrap(),
        "restarted",
    )
    .await
    .unwrap();
    let restarted = setup(reopened.clone());
    let (stop_retention, signal_retention) = oneshot::channel();
    let retention = tokio::spawn(async move {
        restarted
            .run_retention_until(Interval::from_millis(50), async {
                let _ = signal_retention.await;
            })
            .await
            .unwrap();
    });
    timeout(Interval::from_secs(5), async {
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM rf_pulse_servers WHERE node='expired'",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
            > 0
        {
            tokio::time::sleep(Interval::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    stop_retention.send(()).unwrap();
    retention.await.unwrap();
    let persisted = reopened.snapshot(1).await.unwrap();
    assert!(persisted
        .top_requests
        .iter()
        .any(|(route, group)| route == "/payments/{id}" && group.count == 2.0));
    assert_eq!(persisted.servers.len(), 2);
}

#[cfg(feature = "distributed-pulse")]
#[tokio::test]
#[ignore = "requires disposable loopback RF_PULSE_TEST_POSTGRES_URL"]
async fn pulse_cards_authorize_operator_and_report_only_bounded_metrics() {
    use rf_telescope::pulse::{Measurement, Pulse, Recorder};
    use rf_telescope::watchers::job::{JobInfo, JobWatcher};

    let url = std::env::var("RF_PULSE_TEST_POSTGRES_URL").unwrap();
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    let schema = format!("pulse_cards_{}", Uuid::new_v4().simple());
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let options = url.parse::<sqlx::postgres::PgConnectOptions>().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options.options([("search_path", &schema)]))
        .await
        .unwrap();
    let node = format!("cards-{}", Uuid::new_v4().simple());
    let pulse = Pulse::connect(pool.clone(), &node)
        .await
        .unwrap()
        .slow_threshold(Recorder::Jobs, 50.0)
        .unwrap()
        .slow_threshold(Recorder::SlowJobs, 50.0)
        .unwrap()
        .slow_route_threshold("/reports", 100.0)
        .unwrap()
        .filter(|_, label, _| label != "excluded")
        .monitor_disk("app-volume", std::env::current_dir().unwrap())
        .unwrap();
    let telescope = Telescope::new()
        .enabled_in_production(true)
        .watch_requests()
        .with_distributed_pulse(pulse.clone());
    let watcher = JobWatcher::new(telescope.storage().clone());
    let job = JobInfo::new("BuildReport", "reporting");
    watcher.record(job.clone()).await;
    watcher.record(job.clone().processing()).await;
    watcher.record(job.clone().processing().released()).await;
    let mut completed = job.processing().completed();
    completed.duration_ms = Some(250);
    watcher.record(completed).await;
    let mut failed = JobInfo::new("PrepareExport", "reporting")
        .processing()
        .failed("private-fixture-error");
    failed.duration_ms = Some(500);
    watcher.record(failed).await;
    for hit in [true, false, true] {
        pulse
            .record(
                Recorder::Cache,
                "cache-one",
                Measurement {
                    cache_hit: hit,
                    cache_miss: !hit,
                    ..Default::default()
                },
            )
            .await;
    }
    for request in [
        (
            Recorder::Queries,
            "named-query",
            Measurement {
                slow: true,
                duration_ms: Some(1000.0),
                ..Default::default()
            },
        ),
        (
            Recorder::Exceptions,
            "error-category",
            Measurement {
                failed: true,
                ..Default::default()
            },
        ),
        (
            Recorder::Queries,
            "excluded",
            Measurement {
                slow: true,
                ..Default::default()
            },
        ),
        (
            Recorder::OutboundRequests,
            "internal-service",
            Measurement {
                slow: true,
                ..Default::default()
            },
        ),
    ] {
        pulse
            .try_record(request.0, request.1, request.2)
            .await
            .unwrap();
    }
    let actor = Uuid::new_v4();
    pulse
        .record_request_usage(actor, "/reports/{id}", 110.0)
        .await;
    pulse
        .record_request_usage(actor, "/reports/{id}", 90.0)
        .await;
    pulse.record_job_usage(actor).await;
    assert!(pulse
        .try_record(
            Recorder::UsageRequests,
            "user@example.invalid",
            Measurement::default()
        )
        .await
        .is_err());

    let pulse_router = pulse.authorized_dashboard(|req| {
        req.headers()
            .get("authorization")
            .is_some_and(|header| header == "Bearer ops-test")
    });
    let app = axum::Router::new().nest("/pulse", pulse_router);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let http = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let get = |path: &str| client.get(format!("{origin}{path}"));
    for path in [
        "/pulse",
        "/pulse/api/pulse",
        "/pulse/dashboard.js",
        "/pulse/pulse-panel.js",
    ] {
        let denied = get(path).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        assert_eq!(denied.headers()["cache-control"], "private, no-store");
    }
    let page = get("/pulse")
        .bearer_auth("ops-test")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(page.contains("/pulse/dashboard.js"));
    assert!(page.contains("pulse-cards"));
    assert_eq!(
        get("/pulse/api/entries")
            .bearer_auth("ops-test")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/pulse/api/pulse?hours=999")
            .bearer_auth("ops-test")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let (stop, signal) = tokio::sync::oneshot::channel();
    let sampler = tokio::spawn(async move {
        pulse
            .run_server_sampler(std::time::Duration::from_secs(1), async {
                let _ = signal.await;
            })
            .await
            .unwrap();
    });
    let report: Value = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let body: Value = get("/pulse/api/pulse")
                .bearer_auth("ops-test")
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            if body["servers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry["node"] == node)
                && body["disks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["node"] == node)
            {
                break body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    stop.send(()).unwrap();
    sampler.await.unwrap();
    let cards = &report["cards"];
    assert_eq!(cards["slow_jobs"][0][0], "BuildReport");
    assert_eq!(cards["slow_queries"][0][0], "named-query");
    assert_eq!(cards["slow_outbound_requests"][0][0], "internal-service");
    assert_eq!(cards["exceptions"][0][0], "error-category");
    assert_eq!(cards["cache"][0][1]["cache_hits"], 2.0);
    assert_eq!(cards["cache"][0][1]["cache_misses"], 1.0);
    assert_eq!(cards["usage_slow_requests"][0][0], actor.to_string());
    assert_eq!(cards["usage_slow_requests"][0][1]["slow"], 1.0);
    assert_eq!(report["queues"][0]["queued"], 1.0);
    assert_eq!(report["queues"][0]["processing"], 1.0);
    assert_eq!(report["queues"][0]["released"], 1.0);
    assert_eq!(report["queues"][0]["completed"], 1.0);
    assert_eq!(report["queues"][0]["failed"], 1.0);
    assert!(report["disks"]
        .as_array()
        .unwrap()
        .iter()
        .any(|disk| disk["node"] == node && disk["disk"] == "app-volume"));
    assert!(!report.to_string().contains("private-fixture-error"));
    assert!(!report.to_string().contains("excluded"));
    http.abort();
    let _ = http.await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
}

#[tokio::test]
async fn watched_outbound_operations_and_gates_are_redacted_and_queryable_after_restart() {
    use rf_telescope::{ObservedOperation, ObservedOutcome};

    let directory = std::env::temp_dir().join(format!("telescope-operations-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let database = directory.join("history.sqlite");
    let open = || {
        Telescope::new()
            .enabled_in_production(true)
            .with_sqlite(&database)
    };
    let telescope = open().await.unwrap();
    let (base, server) = service(telescope.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = telescope
        .observe(
            ObservedOperation::HttpClient {
                service: "payments",
            },
            client
                .get(format!("{base}/payments/private-id?secret=secret-fixture"))
                .header("Authorization", "Bearer private-fixture")
                .send(),
            |result| {
                result.as_ref().map_or(ObservedOutcome::Failed, |response| {
                    ObservedOutcome::HttpStatus(response.status().as_u16())
                })
            },
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let decision = telescope
        .observe(
            ObservedOperation::Gate { ability: "refund" },
            async { Err::<(), _>("private denial reason") },
            |result| {
                if result.is_ok() {
                    ObservedOutcome::Succeeded
                } else {
                    ObservedOutcome::Denied
                }
            },
        )
        .await;
    assert!(decision.is_err());
    server.abort();
    let _ = server.await;
    drop(telescope);

    let (base, server) = service(open().await.unwrap()).await;
    let http: Value = client
        .get(format!("{base}/ops/api/http-client"))
        .bearer_auth("fixture-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(http["total"], 1);
    assert_eq!(http["http-client"][0]["content"]["status"], "failed");
    assert_eq!(http["http-client"][0]["content"]["http_status"], 502);
    assert_eq!(http["http-client"][0]["content"]["label"], "payments");
    let gates: Value = client
        .get(format!("{base}/ops/api/gates"))
        .bearer_auth("fixture-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(gates["total"], 1);
    assert_eq!(gates["gates"][0]["content"]["status"], "denied");
    assert!(!format!("{http} {gates}").contains("private"));
    assert!(!http.to_string().contains("secret-fixture"));
    assert_eq!(
        client
            .get(format!("{base}/ops/api/http-client"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    server.abort();
    let _ = server.await;
    std::fs::remove_dir_all(directory).unwrap();
}
