#![cfg(feature = "runtime-watchers")]

use std::{
    num::NonZeroUsize,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use async_trait::async_trait;
use axum::{http::StatusCode, Router};
use rf_events::{Event, EventDispatcher, EventError, EventListenerFor, EventResult};
use rf_notifications::{
    Channel, Notifiable, Notification, NotificationChannel, NotificationError, NotificationResult,
    Notifier,
};
use rf_orm::{ModelEvent, DB};
use rf_telescope::{Dashboard, EntryType, Telescope};
use serde::Deserialize;
use serde_json::{json, Value};
use tracing_subscriber::prelude::*;
use uuid::Uuid;

struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Self {
        let folder = std::env::temp_dir().join(format!("telescope-runtime-{}", Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ApplicationEvent(String);

impl Event for ApplicationEvent {
    fn name(&self) -> &'static str {
        "FixtureEvent"
    }
}

struct Listener(Arc<AtomicUsize>);

#[async_trait]
impl EventListenerFor<ApplicationEvent> for Listener {
    async fn handle(&self, event: &ApplicationEvent) -> EventResult<()> {
        assert_eq!(event.0, "secret-event-payload");
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(EventError::DispatchError("secret-event-error".into()))
    }
}

struct Recipient;
impl Notifiable for Recipient {
    fn route_notification_for_mail(&self) -> Option<String> {
        Some("secret-recipient@example.invalid".into())
    }
}

#[async_trait]
impl Notification for Recipient {
    fn via(&self) -> Vec<Channel> {
        vec![Channel::Mail, Channel::Custom("secret-channel".into())]
    }
}

struct ChannelSink(Arc<AtomicUsize>);
#[async_trait]
impl NotificationChannel for ChannelSink {
    async fn send(
        &self,
        _: &dyn Notification,
        recipient: &dyn Notifiable,
    ) -> NotificationResult<()> {
        assert_eq!(
            recipient.route_notification_for_mail().as_deref(),
            Some("secret-recipient@example.invalid")
        );
        self.0.fetch_add(1, Ordering::Relaxed);
        Err(NotificationError::ChannelError(
            "secret-notification-error".into(),
        ))
    }
}

#[tokio::test]
async fn typed_runtime_watchers_preserve_behavior_and_scope_saved_entries() {
    let scratch = Scratch::new();
    let history = scratch.0.join("history.sqlite");
    let open = || {
        Telescope::new()
            .enabled_in_production(true)
            .with_sqlite(&history)
    };
    let telescope = open().await.unwrap();
    let (sink, writer) = telescope
        .runtime_events(NonZeroUsize::new(64).unwrap())
        .unwrap();
    let (stop, shutdown) = tokio::sync::oneshot::channel::<()>();
    let drain = tokio::spawn(writer.run_until(async {
        let _ = shutdown.await;
    }));

    sink.inspect_json(
        "checkout",
        &json!({"secret-key":"secret-dump-value", "nested":{"hidden":17}}),
    );
    let tracing = tracing_subscriber::registry()
        .with(sink.log_layer(tracing::Level::WARN, vec!["fixture.audit"]));
    tracing::subscriber::with_default(tracing, || {
        tracing::warn!(target: "fixture.audit", secret_value = "secret-log-field", "secret-log-message");
        tracing::info!(target: "fixture.audit", "filtered");
        tracing::error!(target: "sqlx::query", "secret-sql");
    });

    let dispatcher = EventDispatcher::new();
    let seen = Arc::new(AtomicUsize::new(0));
    dispatcher.listen(Listener(seen.clone())).await;
    assert!(telescope
        .dispatch_event(&dispatcher, ApplicationEvent("secret-event-payload".into()))
        .await
        .is_err());
    assert_eq!(seen.load(Ordering::Relaxed), 1);

    let sent = Arc::new(AtomicUsize::new(0));
    let mut notifier = Notifier::new();
    notifier.register_channel(Channel::Mail, Arc::new(ChannelSink(sent.clone())));
    let result = telescope
        .notify("welcome", &notifier, &Recipient, &Recipient)
        .await;
    assert_eq!(result.attempted(), 2);
    assert_eq!(sent.load(Ordering::Relaxed), 1);

    let template = scratch.0.join("fixture.html");
    std::fs::write(&template, "<p>{{ hidden }}</p>").unwrap();
    rf_view::ViewEngine::init(&format!("{}/*.html", scratch.0.display())).unwrap();
    let mut context = rf_view::Context::new();
    context.insert("hidden", "secret-view-context");
    assert_eq!(
        sink.render_view("checkout.template", "fixture.html", &context)
            .unwrap(),
        "<p>secret-view-context</p>"
    );
    assert!(sink
        .render_view("missing.template", "secret-template-name", &context)
        .is_err());

    let source = scratch.0.join("models.sqlite");
    let name = format!("telescope-fixture-{}", Uuid::new_v4());
    DB::register_connection(&name, source.to_str().unwrap()).unwrap();
    DB::using(&name, || async {
        DB::statement("CREATE TABLE fixture (id INTEGER PRIMARY KEY, value TEXT NOT NULL)")?;
        DB::transaction(|| async {
            DB::insert(
                "INSERT INTO fixture VALUES (?,?)",
                &[json!(1), json!("secret-model")],
            )?;
            sink.model_after_commit("Invoice", ModelEvent::Created)?;
            let rolled_back = DB::savepoint(|| async {
                DB::update(
                    "UPDATE fixture SET value=? WHERE id=1",
                    &[json!("secret-savepoint")],
                )?;
                sink.model_after_commit("Invoice", ModelEvent::Updated)?;
                Err::<(), String>("fixture rollback".into())
            })
            .await;
            assert!(rolled_back.is_err());
            Ok(())
        })
        .await?;
        Ok(())
    })
    .await
    .unwrap();
    DB::unregister_connection(&name).unwrap();
    assert_eq!(sink.dropped(), 0);
    stop.send(()).unwrap();
    drain.await.unwrap();
    drop(telescope);

    let reopened = open().await.unwrap();
    let entries = reopened.storage().all().await;
    assert_eq!(entries.len(), 7);
    let model = entries
        .iter()
        .find(|entry| entry.entry_type == EntryType::Model)
        .unwrap();
    assert_eq!(model.content["operation"], "created");
    let log = entries
        .iter()
        .find(|entry| entry.entry_type == EntryType::Log)
        .unwrap();
    assert_eq!(log.content["level"], "WARN");
    assert!(!serde_json::to_string(&entries).unwrap().contains("secret-"));
    let admin = |request: &axum::extract::Request| {
        request
            .headers()
            .get("authorization")
            .is_some_and(|v| v == "Bearer fixture-admin")
    };
    let reader = |request: &axum::extract::Request| {
        request
            .headers()
            .get("authorization")
            .is_some_and(|v| v == "Bearer fixture-reader")
    };
    let app = Router::new()
        .nest("/admin", Dashboard::new(reopened.clone()).authorized(admin))
        .nest(
            "/reader",
            Dashboard::new(reopened)
                .authorized_types(vec![EntryType::Log, EntryType::Model], reader),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = |path: String, token| {
        client
            .get(format!("http://{address}{path}"))
            .bearer_auth(token)
    };
    let index = get("/reader".into(), "fixture-reader")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(index.contains("<option>logs</option>"));
    assert!(!index.contains("<option>dumps</option>"));
    assert!(!index.contains(r#"id="pulse""#));
    assert_eq!(
        get("/admin/api/dumps".into(), "fixture-reader")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        get("/reader/api/dumps".into(), "fixture-reader")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get("/reader/api/pulse".into(), "fixture-reader")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let page: Value = get(
        "/reader/api/entries?per_page=1&page=1".into(),
        "fixture-reader",
    )
    .send()
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(page["total"], 2);
    assert_eq!(page["entries"].as_array().unwrap().len(), 1);
    let stats: Value = get("/reader/api/stats".into(), "fixture-reader")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats["total_entries"], 2);
    assert_eq!(stats["by_type"], json!({"log":1,"model":1}));
    let dump = entries
        .iter()
        .find(|entry| entry.entry_type == EntryType::Dump)
        .unwrap();
    assert_eq!(
        get(format!("/reader/api/entry/{}", dump.id), "fixture-reader")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let detail: Value = get(format!("/admin/api/entry/{}", dump.id), "fixture-admin")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        detail["content"],
        json!({"label":"checkout","kind":"object","items":2})
    );
    handle.abort();
    let _ = handle.await;
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct BatchJob {
    confidential_payload: String,
}

#[async_trait]
impl rf_jobs::Job for BatchJob {
    async fn handle(&self, _: rf_jobs::JobContext) -> rf_jobs::JobResult {
        assert_eq!(self.confidential_payload, "secret-batch-payload");
        Ok(())
    }
    fn queue(&self) -> &str {
        "telescope-runtime-batch"
    }
}

#[tokio::test]
#[ignore = "requires RF_TELESCOPE_TEST_REDIS_URL pointing to a disposable Redis"]
async fn native_redis_batch_watcher_records_dispatch_and_real_job_completion() {
    use rf_jobs::{Job, JobBatch, JobContext, QueueManager};

    let url = std::env::var("RF_TELESCOPE_TEST_REDIS_URL").unwrap();
    let queue = QueueManager::new(&url).await.unwrap();
    let telescope = Telescope::new().enabled_in_production(true);
    let batch = JobBatch::new()
        .name("secret-batch-name")
        .add(BatchJob {
            confidential_payload: "secret-batch-payload".into(),
        })
        .unwrap();
    let id = telescope
        .dispatch_batch("billing.batch", batch, &queue)
        .await
        .unwrap();
    let payload = queue
        .pop_nowait("telescope-runtime-batch")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(payload.data["__batch_id"], json!(id));
    let job = serde_json::from_value::<BatchJob>(payload.data.clone()).unwrap();
    job.handle(JobContext::new(
        payload.id,
        payload.queue,
        1,
        payload.max_attempts,
        payload.dispatched_at,
    ))
    .await
    .unwrap();
    queue.handle_batch_job_completion(id).await.unwrap();
    let completed = telescope
        .refresh_batch("billing.batch", &queue, id)
        .await
        .unwrap();
    assert_eq!(completed.status, rf_jobs::BatchStatus::Completed);
    let records = telescope.storage().by_type(EntryType::Batch).await;
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].content["completed"], 1);
    assert_eq!(records[0].content["status"], "completed");
    assert_eq!(records[1].content["status"], "processing");
    assert!(!serde_json::to_string(&records)
        .unwrap()
        .contains("secret-batch"));
    queue.delete_batch(id).await.unwrap();
}

#[tokio::test]
async fn runtime_buffers_report_overflow_and_flush_only_accepted_metadata() {
    let telescope = Telescope::new().enabled_in_production(true);
    let (sink, writer) = telescope
        .runtime_events(NonZeroUsize::new(1).unwrap())
        .unwrap();
    sink.inspect_json("accepted", &Value::Null);
    sink.inspect_json("overflow", &Value::Null);
    assert_eq!(sink.dropped(), 1);
    writer.run_until(std::future::ready(())).await;
    sink.inspect_json("closed", &Value::Null);
    assert_eq!(sink.dropped(), 2);
    let entries = telescope.storage().by_type(EntryType::Dump).await;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].tags, ["accepted"]);
}

#[test]
fn watcher_command_child_fixture() {
    if std::env::var_os("RF_TELESCOPE_WATCHER_COMMAND_CHILD").is_some() {
        println!("secret-command-output");
    }
}

#[tokio::test]
async fn command_watcher_captures_real_process_status_without_arguments_or_output() {
    use rf_telescope::{ObservedOperation, ObservedOutcome};

    let telescope = Telescope::new().enabled_in_production(true);
    let child = tokio::task::spawn_blocking(|| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "watcher_command_child_fixture", "--nocapture"])
            .env("RF_TELESCOPE_WATCHER_COMMAND_CHILD", "1")
            .output()
            .unwrap()
    });
    let output = telescope
        .observe(
            ObservedOperation::Command {
                name: "local.fixture",
            },
            child,
            |result| {
                if result.as_ref().is_ok_and(|child| child.status.success()) {
                    ObservedOutcome::Succeeded
                } else {
                    ObservedOutcome::Failed
                }
            },
        )
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&output.stdout).contains("secret-command-output"));
    let entries = telescope.storage().by_type(EntryType::Command).await;
    assert_eq!(entries[0].content["status"], "succeeded");
    assert!(!serde_json::to_string(&entries)
        .unwrap()
        .contains("secret-command-output"));
}

#[derive(Clone, serde::Serialize, Deserialize)]
struct ScheduledJobFixture(String);

#[async_trait]
impl rf_jobs::Job for ScheduledJobFixture {
    async fn handle(&self, _: rf_jobs::JobContext) -> rf_jobs::JobResult {
        Ok(())
    }
    fn queue(&self) -> &str {
        "telescope-scheduled-job"
    }
}

#[tokio::test]
#[ignore = "requires RF_TELESCOPE_TEST_REDIS_URL pointing to a disposable Redis"]
async fn scheduled_operation_and_redis_watchers_measure_a_real_enqueue_and_read() {
    use rf_jobs::{QueueManager, Scheduler};
    use rf_telescope::{ObservedOperation, ObservedOutcome};
    use std::time::Duration;

    let url = std::env::var("RF_TELESCOPE_TEST_REDIS_URL").unwrap();
    let manager = QueueManager::new(&url).await.unwrap();
    let telescope = Telescope::new().enabled_in_production(true);
    let mut scheduler = Scheduler::new(manager.clone());
    scheduler
        .set_namespace(format!("telescope-{}", Uuid::new_v4()))
        .unwrap();
    scheduler
        .schedule("* * * * * *", "scheduled", || {
            ScheduledJobFixture("secret-scheduled-payload".into())
        })
        .unwrap();
    let enqueued = telescope
        .observe(
            ObservedOperation::Schedule {
                name: "maintenance.fixture",
            },
            async {
                scheduler.start().await.unwrap();
                let result = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let result = telescope
                            .observe(
                                ObservedOperation::Redis {
                                    command: "queue.pop",
                                },
                                manager.pop_nowait("telescope-scheduled-job"),
                                |result| {
                                    if result.is_ok() {
                                        ObservedOutcome::Succeeded
                                    } else {
                                        ObservedOutcome::Failed
                                    }
                                },
                            )
                            .await
                            .unwrap();
                        if let Some(job) = result {
                            break job;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await;
                scheduler.shutdown().await.unwrap();
                result
            },
            |result| {
                if result.is_ok() {
                    ObservedOutcome::Succeeded
                } else {
                    ObservedOutcome::Failed
                }
            },
        )
        .await
        .unwrap();
    assert_eq!(enqueued.data, json!("secret-scheduled-payload"));
    let entries = telescope.storage().all().await;
    assert!(entries
        .iter()
        .any(|entry| entry.entry_type == EntryType::Schedule
            && entry.content["status"] == "succeeded"));
    assert!(entries
        .iter()
        .any(|entry| entry.entry_type == EntryType::Redis && entry.tags == ["queue.pop"]));
    assert!(!serde_json::to_string(&entries)
        .unwrap()
        .contains("secret-scheduled-payload"));
}
