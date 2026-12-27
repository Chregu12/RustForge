use async_trait::async_trait;
use rf_application::{ConsoleRuntime, FoundryApp};
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{
    AppError, ArtifactPort, CommandContext, CommandError, CommandResult, CommandStatus,
    ExecutionOptions, FoundryCommand, MigrationPort, MigrationRun, ResponseFormat, SeedPort,
    SeedRun,
};
use rf_queue::{
    drivers::database::get_migration_sql, DatabaseQueue, Job, JobMetadata, NullQueue, Queue,
    QueueError, Worker,
};
use rf_scheduler::{Scheduler, Task};
use sea_orm::{ConnectionTrait, Database};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

struct Ports(PathBuf);

fn unavailable() -> CommandError {
    CommandError::Message("Fixture port unavailable".into())
}

impl ArtifactPort for Ports {
    fn write_file(&self, name: &str, contents: &str, _: bool) -> Result<(), CommandError> {
        std::fs::write(self.0.join(name), contents)
            .map_err(|error| CommandError::Message(error.to_string()))
    }
}

#[async_trait]
impl MigrationPort for Ports {
    async fn apply(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        Err(unavailable())
    }

    async fn rollback(&self, _: &Value, _: bool) -> Result<MigrationRun, CommandError> {
        Err(unavailable())
    }
}

#[async_trait]
impl SeedPort for Ports {
    async fn run(&self, _: &Value, _: bool) -> Result<SeedRun, CommandError> {
        Err(unavailable())
    }
}

fn application(root: PathBuf, runtime: ConsoleRuntime) -> FoundryApp {
    let ports = Arc::new(Ports(root));
    FoundryApp::builder(
        json!({ "setting": "actual application" }),
        ports.clone(),
        ports.clone(),
        ports,
    )
    .with_console_runtime(runtime)
    .build()
    .unwrap()
}

async fn dispatch(app: &FoundryApp, command: &str, args: &[&str], dry_run: bool) -> CommandResult {
    app.dispatch(
        command,
        args.iter().map(|arg| (*arg).to_owned()).collect(),
        ResponseFormat::Human,
        ExecutionOptions {
            dry_run,
            force: false,
        },
    )
    .await
    .unwrap()
}

#[derive(Clone, Serialize, Deserialize)]
struct JobFixture {
    record: PathBuf,
}

#[async_trait]
impl Job for JobFixture {
    async fn handle(&self) -> Result<(), QueueError> {
        std::fs::write(&self.record, "job handled")
            .map_err(|error| QueueError::JobFailed(error.to_string()))
    }

    fn job_type(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
}

#[tokio::test]
async fn queue_commands_list_and_replay_real_database_jobs() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.execute_unprepared(get_migration_sql("sqlite"))
        .await
        .unwrap();
    let queue = Arc::new(DatabaseQueue::new(db, "fixture".into()));
    let worker = Arc::new(Worker::new(queue.clone()).register::<JobFixture>());
    let app = application(
        temp.path().to_owned(),
        ConsoleRuntime {
            worker: Some(worker),
            failed_jobs: Some(queue.clone()),
            ..Default::default()
        },
    );
    let record = temp.path().join("worked");
    let id = queue
        .push(
            JobMetadata::new(&JobFixture {
                record: record.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(queue.reserve("default").await.unwrap().unwrap().id, id);
    queue
        .fail(&id, "sensitive fixture exception")
        .await
        .unwrap();

    let result = dispatch(&app, "queue:failed", &["--queue=default"], false).await;
    assert!(result
        .message
        .as_deref()
        .unwrap()
        .contains("fixture/default"));
    assert_eq!(result.data.as_ref().unwrap()["total"], 1);
    let json = dispatch(&app, "queue:failed", &["--json"], false).await;
    assert_eq!(
        serde_json::from_str::<Value>(&json.message.unwrap()).unwrap()["total"],
        1
    );
    assert!(!serde_json::to_string(&result)
        .unwrap()
        .contains("sensitive fixture exception"));
    let result = dispatch(&app, "queue:failed", &["--retry"], true).await;
    assert_eq!(result.data.unwrap()["retried"], 0);
    assert_eq!(queue.list_failed(None).await.unwrap().len(), 1);

    let failed_id = queue.list_failed(None).await.unwrap()[0].id.to_string();
    let preview = dispatch(&app, "queue:retry", &[&failed_id, "--queue=default"], true).await;
    assert_eq!(preview.data.unwrap()["matched"], 1);
    let wrong_queue = app
        .dispatch(
            "queue:retry",
            vec![failed_id.clone(), "--queue=other".into()],
            ResponseFormat::Json,
            ExecutionOptions::default(),
        )
        .await;
    assert!(wrong_queue.is_err());
    let result = dispatch(&app, "queue:retry", &[&failed_id, "--queue=default"], false).await;
    assert_eq!(result.data.unwrap()["retried"], 1);
    assert!(queue.list_failed(None).await.unwrap().is_empty());
    let result = dispatch(&app, "queue:work", &["--once"], true).await;
    assert_eq!(result.status, CommandStatus::Success);
    assert!(!record.exists());
    let result = dispatch(&app, "queue:work", &["--once"], false).await;
    assert_eq!(result.status, CommandStatus::Success);
    assert_eq!(std::fs::read_to_string(record).unwrap(), "job handled");
}

struct ScheduledProbe {
    runs: Arc<AtomicUsize>,
    fail: bool,
}

#[async_trait]
impl Task for ScheduledProbe {
    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(std::io::Error::other("scheduled fixture failure").into());
        }
        Ok(())
    }

    fn name(&self) -> &str {
        if self.fail {
            "failing-task"
        } else {
            "fixture-task"
        }
    }
}

struct CacheStep {
    descriptor: CommandDescriptor,
    fail: bool,
}

impl CacheStep {
    fn named(name: &str, fail: bool) -> Arc<Self> {
        Arc::new(Self {
            descriptor: CommandDescriptor::builder(format!("test.{name}"), name)
                .category(CommandKind::Utility)
                .build(),
            fail,
        })
    }
}

#[async_trait]
impl FoundryCommand for CacheStep {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, context: CommandContext) -> Result<CommandResult, CommandError> {
        if self.fail {
            return Ok(CommandResult::failure(AppError::new(
                "FIXTURE_FAILURE",
                "Cache write failed",
            )));
        }
        context.artifacts.write_file(
            &self.descriptor.name.replace(':', "_"),
            context.config["setting"].as_str().unwrap(),
            context.options.force,
        )?;
        Ok(CommandResult::success("Stored"))
    }
}

#[tokio::test]
async fn scheduler_and_optimization_commands_use_registered_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let scheduler = Arc::new(Scheduler::new());
    let runs = Arc::new(AtomicUsize::new(0));
    scheduler
        .schedule(
            "* * * * *",
            ScheduledProbe {
                runs: runs.clone(),
                fail: false,
            },
        )
        .await
        .unwrap();
    let app = application(
        temp.path().to_owned(),
        ConsoleRuntime {
            scheduler: Some(scheduler.clone()),
            optimization_steps: vec![
                CacheStep::named("config", false),
                CacheStep::named("routes", true),
                CacheStep::named("events", false),
            ],
            ..Default::default()
        },
    );

    let result = dispatch(&app, "schedule:list", &[], false).await;
    let rows = result.data.unwrap();
    let next = rows["tasks"][0]["next_run"].as_str().unwrap();
    assert_eq!(rows["tasks"][0]["name"], "fixture-task");
    assert!(result
        .message
        .unwrap()
        .contains(&format!("* * * * *  UTC  {next}  fixture-task")));
    let parsed =
        time::OffsetDateTime::parse(next, &time::format_description::well_known::Rfc3339).unwrap();
    assert_eq!(
        (
            parsed.offset().whole_seconds(),
            parsed.unix_timestamp() % 60
        ),
        (0, 0)
    );
    dispatch(&app, "schedule:run", &[], true).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    let result = dispatch(&app, "schedule:run", &[], false).await;
    assert_eq!(result.data.unwrap()["runs"][0]["status"], "completed");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    scheduler
        .schedule(
            "* * * * *",
            ScheduledProbe {
                runs: runs.clone(),
                fail: true,
            },
        )
        .await
        .unwrap();
    let result = dispatch(&app, "schedule:run", &[], false).await;
    assert_eq!(result.status, CommandStatus::Failure);
    assert_eq!(result.data.unwrap()["failed"], 1);

    assert_eq!(
        dispatch(&app, "optimize", &[], true).await.status,
        CommandStatus::Success
    );
    assert!(!temp.path().join("config").exists());
    let result = dispatch(&app, "optimize", &[], false).await;
    assert_eq!(result.status, CommandStatus::Failure);
    assert_eq!(result.data.unwrap()["completed"], json!(["config"]));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("config")).unwrap(),
        "actual application"
    );
    assert!(!temp.path().join("events").exists());
}

#[tokio::test]
async fn runtime_commands_fail_without_required_services() {
    let temp = tempfile::tempdir().unwrap();
    let app = application(temp.path().to_owned(), ConsoleRuntime::default());
    for command in [
        "queue:failed",
        "queue:work",
        "schedule:list",
        "schedule:run",
        "optimize",
    ] {
        let result = app
            .dispatch(
                command,
                Vec::new(),
                ResponseFormat::Human,
                ExecutionOptions::default(),
            )
            .await;
        assert!(result.is_err(), "{command} must fail when unconfigured");
    }
    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn console_worker_reports_explicit_null_dispatches() {
    let temp = tempfile::tempdir().unwrap();
    let queue = Arc::new(NullQueue::discard_jobs());
    let record = temp.path().join("must-not-run");
    queue
        .push(
            JobMetadata::new(&JobFixture {
                record: record.clone(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let worker = Arc::new(Worker::new(queue).register::<JobFixture>());
    let app = application(
        temp.path().to_owned(),
        ConsoleRuntime {
            worker: Some(worker),
            ..Default::default()
        },
    );
    let result = dispatch(&app, "queue:work", &["--stop-when-empty"], false).await;
    assert!(result.message.unwrap().contains("discarded 1 job(s)"));
    let data = result.data.unwrap();
    assert_eq!(data["jobs_discarded"], 1);
    assert_eq!(data["jobs_processed"], 0);
    assert!(!record.exists());
}

#[tokio::test]
async fn schedule_worker_runs_repeated_tasks_and_rejects_a_duplicate() {
    let temp = tempfile::tempdir().unwrap();
    let scheduler = Arc::new(Scheduler::new());
    let runs = Arc::new(AtomicUsize::new(0));
    scheduler
        .schedule(
            "* * * * * *",
            ScheduledProbe {
                runs: runs.clone(),
                fail: false,
            },
        )
        .await
        .unwrap();
    let app = application(
        temp.path().to_owned(),
        ConsoleRuntime {
            scheduler: Some(scheduler),
            ..Default::default()
        },
    );
    dispatch(&app, "schedule:work", &["--max-time=3"], true).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    let runner = app.clone();
    let run =
        tokio::spawn(
            async move { dispatch(&runner, "schedule:work", &["--max-time=3"], false).await },
        );
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while runs.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(app
        .dispatch(
            "schedule:work",
            vec!["--max-time=1".into()],
            ResponseFormat::Json,
            ExecutionOptions::default(),
        )
        .await
        .is_err());
    assert_eq!(run.await.unwrap().status, CommandStatus::Success);
    assert!(runs.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn optimize_discovers_registered_cache_commands_in_order_over_http() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let temp = tempfile::tempdir().unwrap();
    let app = application(temp.path().to_owned(), ConsoleRuntime::default());
    for handler in [
        "route:cache",
        "config:cache",
        "fixture:cache",
        "event:cache",
    ] {
        app.registry()
            .register(CacheStep::named(handler, false))
            .unwrap();
    }
    let fixture = axum::Router::new().route(
        "/optimize",
        axum::routing::post(move || {
            let app = app.clone();
            async move {
                let result = dispatch(&app, "optimize", &[], false).await;
                axum::Json(result.data.unwrap())
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, fixture).await.unwrap();
    });
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(b"POST /optimize HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        stream.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    let output: Value = serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        output["completed"],
        json!(["config:cache", "event:cache", "route:cache"])
    );
    assert!(temp.path().join("config_cache").is_file());
    assert!(temp.path().join("event_cache").is_file());
    assert!(temp.path().join("route_cache").is_file());
    assert!(!temp.path().join("fixture_cache").exists());
    server.abort();
}

#[cfg(unix)]
#[test]
fn scheduler_process_drains_on_term() {
    use std::{
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let project = tempfile::tempdir().unwrap();
    let started = project.path().join("started");
    let stopped = project.path().join("stopped");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "scheduler_process_fixture", "--ignored"])
        .env("RF_FOUNDRY_SCHEDULER_FIXTURE", project.path())
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !started.exists() && Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    let signaled = started.exists()
        && child.try_wait().unwrap().is_none()
        && Command::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .status()
            .is_ok_and(|status| status.success());
    if !signaled {
        let _ = child.kill();
        let _ = child.wait();
        panic!("scheduler fixture did not receive SIGTERM");
    }
    let status = child.wait().unwrap();
    assert!(status.success());
    assert!(stopped.exists());
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "private fixture for scheduler_process_drains_on_term"]
async fn scheduler_process_fixture() {
    let path = PathBuf::from(std::env::var_os("RF_FOUNDRY_SCHEDULER_FIXTURE").unwrap());
    let scheduler = Arc::new(Scheduler::new());
    struct Marker(PathBuf);

    #[async_trait]
    impl Task for Marker {
        fn name(&self) -> &str {
            "process-marker"
        }
        async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            std::fs::write(&self.0, "")?;
            std::future::pending().await
        }
    }

    scheduler
        .schedule("* * * * *", Marker(path.join("started")))
        .await
        .unwrap();
    let app = application(
        path.clone(),
        ConsoleRuntime {
            scheduler: Some(scheduler),
            ..Default::default()
        },
    );
    let result = dispatch(&app, "schedule:work", &["--max-time=10"], false).await;
    assert_eq!(result.status, CommandStatus::Success);
    std::fs::write(path.join("stopped"), "").unwrap();
}
