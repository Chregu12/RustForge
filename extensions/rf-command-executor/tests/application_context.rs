use async_trait::async_trait;
use rf_application::FoundryApp;
use rf_command_executor::{CommandExecutor, CommandOptions, CommandRegistry};
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{
    AppError, ArtifactPort, CommandContext, CommandError, CommandResult, ExecutionOptions,
    FoundryCommand, MigrationPort, MigrationRun, QueueJob, QueuePort, ResponseFormat, SeedPort,
    SeedRun,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Ports {
    queued: Mutex<Vec<QueueJob>>,
}

fn unavailable() -> CommandError {
    CommandError::Message("Fixture port unavailable".into())
}

impl ArtifactPort for Ports {
    fn write_file(&self, _: &str, _: &str, _: bool) -> Result<(), CommandError> {
        Err(unavailable())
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

#[async_trait]
impl QueuePort for Ports {
    async fn dispatch(&self, job: QueueJob) -> Result<(), CommandError> {
        self.queued.lock().unwrap().push(job);
        Ok(())
    }
}

struct Probe(CommandDescriptor);

#[async_trait]
impl FoundryCommand for Probe {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.0
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        if ctx.args == ["fail"] {
            return Ok(CommandResult::failure(AppError::new(
                "FIXTURE_FAILURE",
                "Handler reported failure",
            )));
        }
        let data = json!({"args": ctx.args, "config": ctx.config, "force": ctx.options.force, "format": ctx.format});
        ctx.cache.put("actual-handler", data.clone(), None).await?;
        Ok(CommandResult::success("handler ran").with_data(data))
    }
}

#[tokio::test]
async fn queued_command_executes_through_foundry_ports_and_propagates_status() {
    let ports = Arc::new(Ports::default());
    let app = FoundryApp::builder(
        json!({"region": "fixture"}),
        ports.clone(),
        ports.clone(),
        ports.clone(),
    )
    .with_queue_port(ports.clone())
    .build()
    .unwrap();
    let context = app
        .command_context(
            "probe",
            vec![],
            ResponseFormat::Json,
            ExecutionOptions::default(),
        )
        .unwrap();
    let registry = Arc::new(CommandRegistry::new());
    registry
        .register(
            "probe".into(),
            Arc::new(Probe(
                CommandDescriptor::builder("fixture.probe", "probe")
                    .category(CommandKind::Utility)
                    .build(),
            )),
        )
        .unwrap();
    let executor = CommandExecutor::new(registry.clone());
    assert!(executor.execute("probe", vec![]).await.is_err());
    assert!(executor.queue("probe", vec![]).await.is_err());
    let unconfigured =
        FoundryApp::bootstrap(Value::Null, ports.clone(), ports.clone(), ports.clone()).unwrap();
    let unconfigured = unconfigured
        .command_context(
            "probe",
            vec![],
            ResponseFormat::Human,
            ExecutionOptions::default(),
        )
        .unwrap();
    let error = executor
        .clone()
        .with_context(unconfigured)
        .queue("probe", vec![])
        .await
        .unwrap_err();
    assert!(error.to_string().contains("No command queue is configured"));

    let executor = executor.with_context(context.clone());
    executor.queue("probe", vec!["run".into()]).await.unwrap();
    assert!(context.cache.get("actual-handler").await.unwrap().is_none());
    let job = ports.queued.lock().unwrap().pop().unwrap();
    let outcome = executor.execute_queued(job).await.unwrap();
    assert_eq!(outcome.exit_code, 0);
    let data = context.cache.get("actual-handler").await.unwrap().unwrap();
    assert_eq!(data["args"], json!(["run"]));
    assert_eq!(data["config"]["region"], "fixture");
    assert_eq!(data["format"], "json");
    let result = executor
        .execute("probe", vec!["fail".into()])
        .await
        .unwrap();
    assert_eq!(result.exit_code, 1);
    assert!(result.stderr().contains("Handler reported failure"));
    assert!(!result.stdout().contains("Handler reported failure"));
    assert!(executor
        .call(
            "probe",
            CommandOptions::new()
                .mode(rf_command_executor::ExecutionMode::Queued)
                .dry_run(true)
        )
        .await
        .is_err());
    assert!(ports.queued.lock().unwrap().is_empty());
}
