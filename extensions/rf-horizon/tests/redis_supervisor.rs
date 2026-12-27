use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use rf_horizon::{
    routes_with_gate, AppState, Horizon, LegacyGate, RedisSupervisor, RedisSupervisorOptions,
    RedisSupervisorPhase, Supervisor, WorkerProcessStatus,
};
use rf_queue::{Job, JobMetadata, Queue, QueueError, RedisQueue};
use serde::{Deserialize, Serialize};
use std::{future::pending, sync::Arc, time::Duration};
use tokio::{
    sync::Notify,
    time::{sleep, timeout},
};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct JobFixture {
    number: u8,
}

#[async_trait]
impl Job for JobFixture {
    async fn handle(&self) -> Result<(), QueueError> {
        Ok(())
    }

    fn job_type(&self) -> &'static str {
        "horizon-fixture"
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(5)
    }
}

async fn fixture(options: RedisSupervisorOptions) -> (RedisSupervisor, RedisQueue) {
    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").expect("set RF_HORIZON_TEST_REDIS_URL");
    let prefix = format!("horizon-test-{}", Uuid::new_v4());
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let supervisor = RedisSupervisor::connect(
        Supervisor::new("primary", "default").timeout(10),
        &url,
        &prefix,
        options,
    )
    .await
    .unwrap();
    (supervisor, producer)
}

async fn wait_for_phase(supervisor: &RedisSupervisor, phase: RedisSupervisorPhase) {
    timeout(Duration::from_secs(5), async {
        loop {
            if supervisor.status().await.phase == phase {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn ready_queue_alerts_share_cooldown_across_supervisors() {
    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let prefix = format!("horizon-wait-{}", Uuid::new_v4());
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let connect = |name| {
        RedisSupervisor::connect(
            Supervisor::new(name, "default"),
            &url,
            &prefix,
            RedisSupervisorOptions::default(),
        )
    };
    let first = connect("one").await.unwrap();
    let second = connect("two").await.unwrap();
    let cooldown = Duration::from_secs(1);
    let threshold = Some(Duration::from_secs(5));
    assert!(first
        .poll_wait_alert("default", threshold, cooldown)
        .await
        .unwrap()
        .is_none());
    let mut job = JobMetadata::new(&JobFixture { number: 8 }).unwrap();
    job.created_at -= chrono::Duration::seconds(10);
    producer.push(job).await.unwrap();
    assert!(first
        .poll_wait_alert("default", None, cooldown)
        .await
        .unwrap()
        .is_none());
    assert!(first
        .poll_wait_alert("default", Some(Duration::ZERO), cooldown)
        .await
        .unwrap()
        .is_none());
    assert!(first
        .poll_wait_alert("unknown", threshold, cooldown)
        .await
        .is_err());
    let (one, two) = tokio::join!(
        first.poll_wait_alert("default", threshold, cooldown),
        second.poll_wait_alert("default", threshold, cooldown),
    );
    let alerts: Vec<_> = [one.unwrap(), two.unwrap()].into_iter().flatten().collect();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].queue, "default");
    assert!(alerts[0].wait_ms >= 10_000);
    let restarted = connect("restarted").await.unwrap();
    assert!(restarted
        .poll_wait_alert("default", threshold, cooldown)
        .await
        .unwrap()
        .is_none());
    sleep(cooldown + Duration::from_millis(20)).await;
    assert!(restarted
        .poll_wait_alert("default", threshold, cooldown)
        .await
        .unwrap()
        .is_some());
    producer.clear("default").await.unwrap();
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn redis_supervisor_reports_running_drains_and_restarts() {
    let (supervisor, producer) = fixture(RedisSupervisorOptions::default()).await;
    let mut first = JobMetadata::new(&JobFixture { number: 1 }).unwrap();
    let trace_id = Uuid::new_v4();
    first.trace_id = Some(trace_id);
    producer.push(first.clone()).await.unwrap();

    supervisor
        .run_until(
            |_| panic!("a pre-signaled shutdown must not launch workers"),
            async {},
        )
        .await
        .unwrap();
    assert_eq!(producer.size("default").await.unwrap(), 1);

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let run = tokio::spawn({
        let supervisor = supervisor.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            supervisor
                .run_until(
                    |worker| {
                        let started = started.clone();
                        let release = release.clone();
                        worker.handle::<JobFixture>(move |job| {
                            let started = started.clone();
                            let release = release.clone();
                            Box::pin(async move {
                                assert_eq!(job.number, 1);
                                assert_eq!(rf_core::current_trace_id(), Some(trace_id));
                                started.notify_one();
                                release.notified().await;
                                Ok(())
                            })
                        })
                    },
                    pending(),
                )
                .await
        }
    });

    timeout(Duration::from_secs(7), started.notified())
        .await
        .unwrap();
    let snapshot = supervisor.status().await;
    assert_eq!(snapshot.phase, RedisSupervisorPhase::Running);
    assert_eq!(snapshot.workers.len(), 1);
    assert_eq!(snapshot.workers[0].status, WorkerProcessStatus::Running);
    assert_eq!(
        snapshot.workers[0].current_job.as_ref().unwrap().id,
        first.id
    );
    assert_eq!(snapshot.workers[0].jobs_processed, 0);

    let duplicate = supervisor
        .run_until(|worker| worker, async {})
        .await
        .unwrap_err();
    assert!(duplicate.to_string().contains("active run"));
    let horizon = Horizon::builder()
        .redis_supervisor(supervisor.clone())
        .unwrap()
        .build();

    // Exercise the same request extensions that application authentication
    // middleware supplies after verifying the caller.
    #[derive(Clone)]
    struct AuthenticatedOperator;
    let app = horizon.runtime_routes(|request| {
        request
            .extensions()
            .get::<AuthenticatedOperator>()
            .is_some()
    });
    let route = "/horizon/api/runtime/supervisors";
    let denied = app
        .clone()
        .oneshot(Request::get(route).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let mut allowed = Request::get(route).body(Body::empty()).unwrap();
    allowed.extensions_mut().insert(AuthenticatedOperator);
    let response = app.clone().oneshot(allowed).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 16_384).await.unwrap();
    let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(report[0]["phase"], "running");
    assert_eq!(report[0]["workers"][0]["current_job"]["id"], first.id);

    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let manager = rf_jobs::QueueManager::new(&url).await.unwrap();
    let legacy = routes_with_gate(
        AppState::new(horizon, manager),
        LegacyGate::new(|request| {
            request
                .extensions()
                .get::<AuthenticatedOperator>()
                .is_some()
        }),
    );
    for path in ["/horizon/api/workers", "/horizon/api/monitoring"] {
        let mut request = Request::get(path).body(Body::empty()).unwrap();
        request.extensions_mut().insert(AuthenticatedOperator);
        let response = legacy.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 16_384).await.unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let worker = &report["workers"][0];
        assert_eq!(worker["source"], "redis_supervisor");
        assert_eq!(worker["current_job"]["id"], first.id);
        assert!(worker.get("pid").is_none());
        assert!(worker.get("cpu_usage").is_none());
        assert!(worker.get("memory_usage").is_none());
    }

    let mut write = Request::post(route).body(Body::empty()).unwrap();
    write.extensions_mut().insert(AuthenticatedOperator);
    assert_eq!(
        app.oneshot(write).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );

    producer
        .push(JobMetadata::new(&JobFixture { number: 2 }).unwrap())
        .await
        .unwrap();
    assert!(supervisor.request_stop());
    wait_for_phase(&supervisor, RedisSupervisorPhase::Draining).await;
    assert!(!run.is_finished());
    release.notify_one();
    timeout(Duration::from_secs(7), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!supervisor.request_stop());
    let stopped = supervisor.status().await;
    assert_eq!(stopped.phase, RedisSupervisorPhase::Stopped);
    assert_eq!(stopped.workers[0].jobs_processed, 1);
    assert_eq!(producer.size("default").await.unwrap(), 1);

    let second_done = Arc::new(Notify::new());
    timeout(
        Duration::from_secs(7),
        supervisor.run_until(
            |worker| {
                let done = second_done.clone();
                worker.handle::<JobFixture>(move |job| {
                    let done = done.clone();
                    Box::pin(async move {
                        assert_eq!(job.number, 2);
                        done.notify_one();
                        Ok(())
                    })
                })
            },
            second_done.notified(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(supervisor.status().await.workers[0].jobs_processed, 1);
    assert_eq!(producer.size("default").await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn redis_queue_metrics_sample_fixed_priority_workers_and_persist_across_restart() {
    use rf_horizon::{BalanceStrategy, HorizonFacade, WorkerPoolPolicy};
    use std::num::NonZeroUsize;

    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let prefix = format!("horizon-metrics-{}", Uuid::new_v4());
    let connect = || async {
        RedisSupervisor::connect(
            Supervisor::new("metrics", "high").balance_strategy(BalanceStrategy::Fixed),
            &url,
            &prefix,
            RedisSupervisorOptions::default(),
        )
        .await
        .unwrap()
        .with_pool_policy(WorkerPoolPolicy {
            queues: vec!["high".into(), "low".into()],
            ..Default::default()
        })
        .unwrap()
    };
    let supervisor = connect().await;
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let horizon = Horizon::builder()
        .monitor_queue("high")
        .redis_supervisor(supervisor.clone())
        .unwrap()
        .build();
    let router = routes_with_gate(
        AppState::new(horizon, rf_jobs::QueueManager::new(&url).await.unwrap()),
        LegacyGate::new(|req| {
            req.headers()
                .get("authorization")
                .is_some_and(|value| value == "Bearer fixture")
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let base = format!("{origin}/horizon/api/runtime");
    let http = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let metrics_url = format!("{base}/queue-metrics/metrics");
    let snapshots_url = format!("{base}/queue-snapshots/metrics");
    let job_metrics_url = format!("{base}/job-metrics/metrics");
    let job_snapshots_url = format!("{base}/job-snapshots/metrics");
    for path in [
        &metrics_url,
        &snapshots_url,
        &job_metrics_url,
        &job_snapshots_url,
    ] {
        assert_eq!(
            client.get(path).send().await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }
    let retain = NonZeroUsize::new(2).unwrap();
    let dashboard = client
        .get(format!("{origin}/horizon"))
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(dashboard.contains("supervisor-metrics-panel"));
    assert!(dashboard.contains("metric-snapshots"));
    supervisor.capture_queue_snapshot(retain).await.unwrap();

    let mut low_job = JobMetadata::new(&JobFixture { number: 1 }).unwrap();
    low_job.queue = "low".into();
    low_job.created_at -= chrono::TimeDelta::seconds(2);
    producer.push(low_job).await.unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let running = tokio::spawn({
        let (supervisor, started, release) = (supervisor.clone(), started.clone(), release.clone());
        async move {
            supervisor
                .run_until(
                    |worker| {
                        let (started, release) = (started.clone(), release.clone());
                        worker.handle::<JobFixture>(move |_| {
                            let (started, release) = (started.clone(), release.clone());
                            Box::pin(async move {
                                started.notify_one();
                                release.notified().await;
                                Ok(())
                            })
                        })
                    },
                    pending(),
                )
                .await
                .unwrap();
        }
    });
    timeout(Duration::from_secs(7), started.notified())
        .await
        .unwrap();

    let mut queued = JobMetadata::new(&JobFixture { number: 2 }).unwrap();
    queued.queue = "high".into();
    producer.push(queued).await.unwrap();
    let live: serde_json::Value = client
        .get(&metrics_url)
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live["high"]["jobs_pending"], 1);
    assert_eq!(live["high"]["jobs_processing"], 0);
    assert_eq!(live["low"]["jobs_pending"], 0);
    assert_eq!(live["low"]["jobs_processing"], 1);

    let live_jobs: rf_horizon::JobMetricsSnapshot = client
        .get(&job_metrics_url)
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_jobs.jobs["horizon-fixture"].processing, 1);
    let active = supervisor.capture_queue_snapshot(retain).await.unwrap();
    assert_eq!(active.queues["low"].processing, 1);
    supervisor
        .capture_job_snapshot(NonZeroUsize::MIN)
        .await
        .unwrap();
    let facade_store = tokio::task::spawn_blocking({
        let supervisor = supervisor.clone();
        move || {
            assert!(HorizonFacade::queue_metrics("low").is_none());
            HorizonFacade::use_redis_supervisor(supervisor);
            assert_eq!(
                HorizonFacade::queue_metrics("low").unwrap().jobs_processing,
                1
            );
            assert!(HorizonFacade::try_queue_metrics("unknown")
                .unwrap()
                .is_none());
            HorizonFacade::capture_metrics_snapshot().unwrap();
            HorizonFacade::snapshot_store()
        }
    })
    .await
    .unwrap();
    let facade_snapshot = facade_store
        .latest()
        .await
        .expect("facade captured live metrics");
    assert_eq!(facade_snapshot.queues["low"].processing, 1);

    assert!(supervisor.request_stop());
    release.notify_one();
    timeout(Duration::from_secs(7), running)
        .await
        .unwrap()
        .unwrap();
    let finished = supervisor.capture_queue_snapshot(retain).await.unwrap();
    assert_eq!(finished.queues["low"].processing, 0);
    assert_eq!(finished.queues["low"].completed, 1);
    assert_eq!(finished.queues["low"].throughput, 1.0);
    assert!(finished.queues["low"].avg_wait_time >= 2.0);
    assert_eq!(finished.queues["high"].pending, 1);
    let finished_jobs = supervisor
        .capture_job_snapshot(NonZeroUsize::MIN)
        .await
        .unwrap();
    let observed_job = &finished_jobs.jobs["horizon-fixture"];
    assert_eq!(observed_job.processing, 0);
    assert_eq!(observed_job.completed, 1);
    assert_eq!(observed_job.completions_per_minute, 1);

    let listed: Vec<rf_horizon::MetricSnapshot> = client
        .get(format!("{snapshots_url}?limit=1"))
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].timestamp, finished.timestamp);
    let jobs: Vec<rf_horizon::JobMetricsSnapshot> = client
        .get(&job_snapshots_url)
        .bearer_auth("fixture")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].timestamp, finished_jobs.timestamp);
    http.abort();
    assert!(http.await.unwrap_err().is_cancelled());
    tokio::task::spawn_blocking(HorizonFacade::reset)
        .await
        .unwrap();
    drop(supervisor);

    let restarted = connect().await;
    let retained = restarted
        .queue_snapshots(NonZeroUsize::new(10).unwrap())
        .await
        .unwrap();
    assert_eq!(retained.len(), 2);
    assert_eq!(retained[0].timestamp, finished.timestamp);
    assert_eq!(retained[1].timestamp, active.timestamp);
    assert_eq!(
        restarted.queue_metrics().await.unwrap()["low"].jobs_processed,
        1
    );
    restarted.clear_queue_snapshots().await.unwrap();
    assert!(restarted.queue_snapshots(retain).await.unwrap().is_empty());
    let jobs = restarted.job_snapshots(retain).await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].jobs["horizon-fixture"].completed, 1);
    restarted.clear_job_snapshots().await.unwrap();
    assert!(restarted.job_snapshots(retain).await.unwrap().is_empty());
    assert_eq!(restarted.history().await.unwrap().len(), 1);
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn redis_supervisor_enforces_shutdown_deadline_and_recovers_abandoned_job() {
    let (supervisor, producer) = fixture(RedisSupervisorOptions {
        reservation_timeout: Duration::from_millis(100),
        shutdown_timeout: Duration::from_millis(100),
        poll_interval: Duration::from_millis(20),
    })
    .await;
    let mut metadata = JobMetadata::new(&JobFixture { number: 3 }).unwrap();
    metadata.timeout_secs = 1;
    producer.push(metadata.clone()).await.unwrap();

    let started = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    struct NotifyOnDrop(Arc<Notify>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    let run = tokio::spawn({
        let supervisor = supervisor.clone();
        let started = started.clone();
        let cancelled = cancelled.clone();
        async move {
            supervisor
                .run_until(
                    |worker| {
                        let started = started.clone();
                        let cancelled = cancelled.clone();
                        worker.handle::<JobFixture>(move |_| {
                            let started = started.clone();
                            let cancelled = cancelled.clone();
                            Box::pin(async move {
                                let _drop = NotifyOnDrop(cancelled);
                                started.notify_one();
                                pending().await
                            })
                        })
                    },
                    pending(),
                )
                .await
        }
    });
    timeout(Duration::from_secs(7), started.notified())
        .await
        .unwrap();
    assert_eq!(
        supervisor.status().await.workers[0]
            .current_job
            .as_ref()
            .unwrap()
            .id,
        metadata.id,
    );

    supervisor.request_stop();
    let error = timeout(Duration::from_secs(5), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("shutdown deadline"));
    timeout(Duration::from_secs(5), cancelled.notified())
        .await
        .unwrap();
    let stopped = supervisor.status().await;
    assert_eq!(stopped.phase, RedisSupervisorPhase::TimedOut);
    assert_eq!(stopped.workers[0].jobs_processed, 0);

    let recovered = Arc::new(Notify::new());
    timeout(
        Duration::from_secs(8),
        supervisor.run_until(
            |worker| {
                let recovered = recovered.clone();
                worker.handle::<JobFixture>(move |job| {
                    let recovered = recovered.clone();
                    Box::pin(async move {
                        assert_eq!(job.number, 3);
                        recovered.notify_one();
                        Ok(())
                    })
                })
            },
            recovered.notified(),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        supervisor.status().await.phase,
        RedisSupervisorPhase::Stopped
    );
    assert_eq!(supervisor.status().await.workers[0].jobs_processed, 1);
    assert_eq!(producer.size("default").await.unwrap(), 0);
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn operator_http_pauses_resumes_terminates_and_reads_durable_attempts() {
    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let prefix = format!("horizon-control-test-{}", Uuid::new_v4());
    let config = Supervisor::new("primary", "default").timeout(10).tries(2);
    let supervisor = RedisSupervisor::connect(
        config.clone(),
        &url,
        &prefix,
        RedisSupervisorOptions::default(),
    )
    .await
    .unwrap();
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let run = tokio::spawn({
        let supervisor = supervisor.clone();
        async move {
            supervisor
                .run_until(
                    |worker| {
                        worker.handle::<JobFixture>(|job| {
                            Box::pin(async move {
                                if job.number == 2 {
                                    return Err(QueueError::JobFailed(
                                        "sensitive-fixture-error".into(),
                                    ));
                                }
                                Ok(())
                            })
                        })
                    },
                    pending(),
                )
                .await
        }
    });
    wait_for_phase(&supervisor, RedisSupervisorPhase::Running).await;
    let app = Horizon::builder()
        .redis_supervisor(supervisor.clone())
        .unwrap()
        .build()
        .runtime_operator_routes(LegacyGate::new(|request| {
            request
                .headers()
                .get("authorization")
                .is_some_and(|value| value == "Bearer local-operator")
        }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let root = format!(
        "http://{}/horizon/api/runtime",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let control = |action: &str| client.post(format!("{root}/supervisors/primary/{action}"));
    let allowed = |action: &str| {
        control(action)
            .bearer_auth("local-operator")
            .header("X-RustForge-Horizon-Intent", "write")
    };
    assert_eq!(
        control("pause").send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        control("pause")
            .bearer_auth("local-operator")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        allowed("pause").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    wait_for_phase(&supervisor, RedisSupervisorPhase::Paused).await;
    let job = JobMetadata::new(&JobFixture { number: 1 }).unwrap();
    producer.push(job.clone()).await.unwrap();
    sleep(Duration::from_millis(400)).await;
    assert_eq!(producer.size("default").await.unwrap(), 1);
    assert_eq!(
        allowed("resume").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    timeout(Duration::from_secs(6), async {
        while supervisor.history().await.unwrap().is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let mut failure = JobMetadata::new(&JobFixture { number: 2 }).unwrap();
    failure.backoff_secs = vec![1];
    producer.push(failure.clone()).await.unwrap();
    timeout(Duration::from_secs(8), async {
        while supervisor.history().await.unwrap().len() < 3 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        allowed("terminate").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    timeout(Duration::from_secs(7), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    wait_for_phase(&supervisor, RedisSupervisorPhase::Stopped).await;
    let history: serde_json::Value = client
        .get(format!("{root}/history/primary"))
        .bearer_auth("local-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history[2]["id"], job.id);
    assert_eq!(history[2]["outcome"], "completed");
    assert_eq!(history[1]["outcome"], "retrying");
    assert_eq!(history[0]["id"], failure.id);
    assert_eq!(history[0]["outcome"], "failed");
    assert_eq!(history[0]["attempt"], 2);
    assert!(history[0].get("data").is_none());
    assert!(!history.to_string().contains("sensitive-fixture"));
    let metrics: serde_json::Value = client
        .get(format!("{root}/metrics/primary"))
        .bearer_auth("local-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metrics["completed"], 1);
    assert_eq!(metrics["failed"], 1);
    assert_eq!(metrics["retrying"], 1);
    let filtered: serde_json::Value = client
        .get(format!("{root}/history/primary?outcome=failed&limit=1"))
        .bearer_auth("local-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(filtered.as_array().unwrap().len(), 1);
    assert_eq!(filtered[0]["id"], failure.id);
    let detail: serde_json::Value = client
        .get(format!("{root}/history/primary/{}", failure.id))
        .bearer_auth("local-operator")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.as_array().unwrap().len(), 2);
    let restarted =
        RedisSupervisor::connect(config, &url, &prefix, RedisSupervisorOptions::default())
            .await
            .unwrap();
    assert_eq!(restarted.history().await.unwrap()[0].id, failure.id);
    server.abort();
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn adaptive_pool_rebalances_and_recycles_real_redis_workers() {
    use rf_horizon::{BalanceStrategy, WorkerPoolPolicy};
    use tokio::sync::Semaphore;

    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let prefix = format!("horizon-adaptive-{}", Uuid::new_v4());
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let mut config = Supervisor::new("adaptive", "critical")
        .balance_strategy(BalanceStrategy::Auto)
        .max_processes(4)
        .balance_cooldown(1)
        .timeout(10);
    config.balance_max_shift = 1;
    let supervisor =
        RedisSupervisor::connect(config, &url, &prefix, RedisSupervisorOptions::default())
            .await
            .unwrap()
            .with_pool_policy(WorkerPoolPolicy {
                queues: vec!["critical".into(), "bulk".into()],
                max_jobs: Some(1),
                ..Default::default()
            })
            .unwrap();
    let release = Arc::new(Semaphore::new(0));
    let running = tokio::spawn({
        let supervisor = supervisor.clone();
        let release = release.clone();
        async move {
            supervisor
                .run_until(
                    move |worker| {
                        let release = release.clone();
                        worker.handle::<JobFixture>(move |_| {
                            let release = release.clone();
                            Box::pin(async move {
                                release.acquire().await.unwrap().forget();
                                Ok(())
                            })
                        })
                    },
                    pending(),
                )
                .await
                .unwrap();
        }
    });

    let app = Horizon::builder()
        .redis_supervisor(supervisor.clone())
        .unwrap()
        .build()
        .runtime_operator_routes(LegacyGate::new(|request| {
            request
                .headers()
                .get("authorization")
                .is_some_and(|value| value == "Bearer local-operator")
        }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let root = format!(
        "http://{}/horizon/api/runtime/supervisors/adaptive",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    let control = |action: &str| {
        client
            .post(format!("{root}/{action}"))
            .bearer_auth("local-operator")
            .header("X-RustForge-Horizon-Intent", "write")
    };
    let workers = |queue: &'static str, count: usize, active: bool| {
        let supervisor = supervisor.clone();
        async move {
            timeout(Duration::from_secs(8), async {
                loop {
                    let snapshot = supervisor.status().await;
                    let matched: Vec<_> = snapshot
                        .workers
                        .into_iter()
                        .filter(|worker| {
                            worker.queue == queue && (!active || worker.current_job.is_some())
                        })
                        .collect();
                    if matched.len() == count {
                        return matched;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("queue did not reach the expected worker allocation")
        }
    };
    let original = workers("bulk", 1, false).await.remove(0).id;
    assert_eq!(
        control("maintenance-on").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert!(supervisor.status().await.maintenance);
    for number in 0..8 {
        let mut job = JobMetadata::new(&JobFixture { number }).unwrap();
        job.queue = "bulk".into();
        producer.push(job).await.unwrap();
    }
    sleep(Duration::from_millis(250)).await;
    assert_eq!(producer.size("bulk").await.unwrap(), 8);
    assert_eq!(
        control("maintenance-off").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    assert_eq!(
        control("rebalance").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    workers("bulk", 2, true).await;
    workers("bulk", 3, true).await;
    workers("critical", 1, false).await;
    assert_eq!(supervisor.status().await.workers.len(), 4);
    release.add_permits(8);
    timeout(Duration::from_secs(8), async {
        while supervisor.history().await.unwrap().len() < 8 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let replacement = workers("bulk", 1, false).await.remove(0).id;
    assert_ne!(original, replacement);
    assert_eq!(producer.size("bulk").await.unwrap(), 0);
    assert_eq!(
        control("terminate").send().await.unwrap().status(),
        StatusCode::ACCEPTED
    );
    timeout(Duration::from_secs(8), running)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        supervisor.status().await.phase,
        RedisSupervisorPhase::Stopped
    );
    server.abort();
}

#[test]
fn isolated_job_child_fixture() {
    use std::io::Read;

    if std::env::var_os("RF_HORIZON_TEST_PROCESS_CHILD").is_none() {
        return;
    }
    let mut raw = Vec::new();
    std::io::stdin().read_to_end(&mut raw).unwrap();
    let job: JobFixture = serde_json::from_slice(&raw).unwrap();
    match job.number {
        1 => (),
        2 => std::thread::sleep(Duration::from_secs(12)),
        _ => panic!("private child output"),
    }
}

fn isolated_job_fixture(limit: usize) -> rf_horizon::ProcessJob {
    rf_horizon::ProcessJob::new(
        std::env::current_exe().unwrap(),
        Duration::from_secs(2),
        limit,
    )
    .unwrap()
    .arg("--exact")
    .arg("isolated_job_child_fixture")
    .env("RF_HORIZON_TEST_PROCESS_CHILD", "1")
}

#[tokio::test]
async fn process_handler_bounds_input_and_hides_child_output() {
    assert!(matches!(
        isolated_job_fixture(1).run(&JobFixture { number: 1 }).await,
        Err(QueueError::PermanentFailure(_))
    ));
    isolated_job_fixture(128)
        .run(&JobFixture { number: 1 })
        .await
        .unwrap();
    let failure = isolated_job_fixture(128)
        .run(&JobFixture { number: 3 })
        .await
        .unwrap_err()
        .to_string();
    assert!(!failure.contains("private child output"));
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn redis_acknowledges_isolated_job_status_and_deadlines() {
    let (supervisor, producer) = fixture(RedisSupervisorOptions::default()).await;
    let success = JobMetadata::new(&JobFixture { number: 1 }).unwrap();
    let mut timeout_job = JobMetadata::new(&JobFixture { number: 2 }).unwrap();
    timeout_job.max_retries = 0;
    producer.push(success.clone()).await.unwrap();
    producer.push(timeout_job.clone()).await.unwrap();
    let runner = tokio::spawn({
        let supervisor = supervisor.clone();
        async move {
            supervisor
                .run_until(
                    |worker| isolated_job_fixture(128).register::<JobFixture>(worker),
                    pending(),
                )
                .await
                .unwrap();
        }
    });
    let history = timeout(Duration::from_secs(10), async {
        loop {
            let history = supervisor.history().await.unwrap();
            if history.len() >= 2 {
                break history;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(history.iter().any(|attempt| attempt.id == success.id
        && attempt.outcome == rf_horizon::AttemptOutcome::Completed));
    assert!(history.iter().any(|attempt| attempt.id == timeout_job.id
        && attempt.outcome == rf_horizon::AttemptOutcome::Failed
        && attempt.duration_ms >= 1_900));
    supervisor.request_stop();
    timeout(Duration::from_secs(8), runner)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        supervisor.status().await.phase,
        RedisSupervisorPhase::Stopped
    );
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn forced_maintenance_allows_work_but_respects_pause_and_runtime_recycling() {
    let (supervisor, producer) = fixture(RedisSupervisorOptions::default()).await;
    let supervisor = supervisor
        .with_pool_policy(rf_horizon::WorkerPoolPolicy {
            force_during_maintenance: true,
            max_runtime: Some(Duration::from_secs(2)),
            ..Default::default()
        })
        .unwrap();
    supervisor.set_maintenance(true).await;
    let ran = Arc::new(Notify::new());
    let run = tokio::spawn({
        let supervisor = supervisor.clone();
        let ran = ran.clone();
        async move {
            supervisor
                .run_until(
                    move |worker| {
                        let ran = ran.clone();
                        worker.handle::<JobFixture>(move |_| {
                            let ran = ran.clone();
                            Box::pin(async move {
                                ran.notify_one();
                                Ok(())
                            })
                        })
                    },
                    pending(),
                )
                .await
                .unwrap();
        }
    });
    producer
        .push(JobMetadata::new(&JobFixture { number: 1 }).unwrap())
        .await
        .unwrap();
    timeout(Duration::from_secs(6), ran.notified())
        .await
        .unwrap();
    let id = supervisor.status().await.workers.remove(0).id;
    assert!(supervisor.set_paused(true).await);
    producer
        .push(JobMetadata::new(&JobFixture { number: 2 }).unwrap())
        .await
        .unwrap();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(producer.size("default").await.unwrap(), 1);
    assert!(supervisor.set_paused(false).await);
    timeout(Duration::from_secs(6), ran.notified())
        .await
        .unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            if supervisor
                .status()
                .await
                .workers
                .iter()
                .any(|worker| worker.id != id)
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    supervisor.request_stop();
    timeout(Duration::from_secs(8), run).await.unwrap().unwrap();
}

#[tokio::test]
#[ignore = "requires RF_HORIZON_TEST_REDIS_URL pointing to a disposable Redis"]
async fn fleet_controls_independent_worker_registrations() {
    use rf_horizon::{FleetCommand, SupervisorFleet};

    let url = std::env::var("RF_HORIZON_TEST_REDIS_URL").unwrap();
    let prefix = format!("horizon-fleet-{}", Uuid::new_v4());
    let fleet = SupervisorFleet::connect(&url, &prefix).await.unwrap();
    let producer = RedisQueue::new(&url, &prefix).await.unwrap();
    let mut runs = Vec::new();
    let mut control_tasks = Vec::new();
    let mut supervisors = Vec::new();
    for name in ["worker-a", "worker-b"] {
        let supervisor = RedisSupervisor::connect(
            Supervisor::new(name, "default"),
            &url,
            &prefix,
            RedisSupervisorOptions::default(),
        )
        .await
        .unwrap();
        let worker = supervisor.clone();
        runs.push(tokio::spawn(async move {
            worker
                .run_until(|worker| worker.register::<JobFixture>(), pending())
                .await
        }));
        wait_for_phase(&supervisor, RedisSupervisorPhase::Running).await;
        let control = SupervisorFleet::connect(&url, &prefix).await.unwrap();
        let local = supervisor.clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            control
                .serve_until(name, local, async {
                    let _ = stopped.await;
                })
                .await
        });
        control_tasks.push((stop, task));
        supervisors.push(supervisor);
    }
    let replicas = timeout(Duration::from_secs(5), async {
        loop {
            let replicas = fleet.replicas().await.unwrap();
            if replicas.len() == 2 {
                break replicas;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    let router = fleet.operator_routes(LegacyGate::new(|request| {
        request
            .headers()
            .get("authorization")
            .is_some_and(|value| value == "Bearer fixture")
    }));
    let first_target = format!("/horizon/api/fleet/replicas/{}/commands", replicas[0].id);
    let unauthorized = router
        .clone()
        .oneshot(
            Request::get("/horizon/api/fleet/replicas")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::FORBIDDEN);
    let missing_intent = router
        .clone()
        .oneshot(
            Request::post(&first_target)
                .header("authorization", "Bearer fixture")
                .header("content-type", "application/json")
                .body(Body::from("\"pause\""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing_intent.status(), StatusCode::FORBIDDEN);
    let accepted = router
        .clone()
        .oneshot(
            Request::post(&first_target)
                .header("authorization", "Bearer fixture")
                .header("x-rustforge-horizon-intent", "write")
                .header("content-type", "application/json")
                .body(Body::from("\"pause\""))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::ACCEPTED);
    let receipt: Uuid =
        serde_json::from_slice(&to_bytes(accepted.into_body(), 1024).await.unwrap()).unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            let response = router
                .clone()
                .oneshot(
                    Request::get(format!("/horizon/api/fleet/commands/{receipt}"))
                        .header("authorization", "Bearer fixture")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            if to_bytes(response.into_body(), 1024).await.unwrap() == "true" {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let apply = |replica, command| {
        let control = fleet.clone();
        async move {
            let receipt = control.send(replica, command).await.unwrap();
            timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(applied) = control.acknowledgement(receipt).await.unwrap() {
                        assert!(applied);
                        break;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
    };
    for replica in &replicas {
        apply(replica.id, FleetCommand::Pause).await;
    }
    for supervisor in &supervisors {
        assert_eq!(
            supervisor.status().await.phase,
            RedisSupervisorPhase::Paused
        );
    }
    producer
        .push(JobMetadata::new(&JobFixture { number: 5 }).unwrap())
        .await
        .unwrap();
    sleep(Duration::from_millis(50)).await;
    assert_eq!(producer.size("default").await.unwrap(), 1);

    apply(replicas[0].id, FleetCommand::Resume).await;
    timeout(Duration::from_secs(5), async {
        while producer.size("default").await.unwrap() != 0 {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    for replica in &replicas {
        apply(replica.id, FleetCommand::Terminate).await;
    }
    for run in runs {
        timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    for (stop, task) in control_tasks {
        stop.send(()).unwrap();
        timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    assert!(fleet.replicas().await.unwrap().is_empty());
    assert!(fleet
        .send(replicas[0].id, FleetCommand::Resume)
        .await
        .is_err());
}
