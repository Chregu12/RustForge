use async_trait::async_trait;
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{AppError, CommandContext, CommandError, CommandResult, FoundryCommand};
use rf_scheduler::{Scheduler, TaskRunOutcome};
use serde_json::json;
use std::{fmt::Write, sync::Arc};

pub struct ScheduleListCommand {
    descriptor: CommandDescriptor,
    scheduler: Option<Arc<Scheduler>>,
}

impl Default for ScheduleListCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleListCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.schedule_list", "schedule:list")
                .summary("List registered scheduler tasks")
                .category(CommandKind::Utility)
                .build(),
            scheduler: None,
        }
    }

    pub fn with_scheduler(mut self, scheduler: Arc<Scheduler>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }
}

#[async_trait]
impl FoundryCommand for ScheduleListCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let scheduler = configured(&self.scheduler)?;
        if ctx
            .args
            .iter()
            .any(|arg| !matches!(arg.as_str(), "--json" | "--format=json"))
        {
            return Err(CommandError::Message(
                "Unsupported schedule:list argument".into(),
            ));
        }
        let tasks = scheduler.tasks().await;
        let mut message = format!("{} scheduled task(s)", tasks.len());
        let rows: Vec<_> = tasks
            .into_iter()
            .map(|task| {
                let expression = task
                    .expression
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let next = task.next_run.map(|run| run.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string());
                let _ = write!(
                    message,
                    "\n{}  {}  {}  {}",
                    expression, task.timezone, next.as_deref().unwrap_or("—"), task.name
                );
                json!({"name": task.name, "expression": task.expression, "timezone": task.timezone, "next_run": next})
            })
            .collect();
        let data = json!({"total": rows.len(), "tasks": rows});
        if !ctx.args.is_empty() {
            message = serde_json::to_string_pretty(&data)
                .map_err(|error| CommandError::Message(error.to_string()))?;
        }
        Ok(CommandResult::success(message).with_data(data))
    }
}

pub struct ScheduleRunCommand {
    descriptor: CommandDescriptor,
    scheduler: Option<Arc<Scheduler>>,
}

impl Default for ScheduleRunCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl ScheduleRunCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.schedule_run", "schedule:run")
                .summary("Run due tasks on the configured scheduler")
                .category(CommandKind::Runtime)
                .build(),
            scheduler: None,
        }
    }

    pub fn with_scheduler(mut self, scheduler: Arc<Scheduler>) -> Self {
        self.scheduler = Some(scheduler);
        self
    }
}

fn configured(scheduler: &Option<Arc<Scheduler>>) -> Result<&Scheduler, CommandError> {
    scheduler
        .as_deref()
        .ok_or_else(|| CommandError::Message("No application scheduler is configured".into()))
}

#[async_trait]
impl FoundryCommand for ScheduleRunCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let scheduler = configured(&self.scheduler)?;
        if !ctx.args.is_empty() || ctx.options.force {
            return Err(CommandError::Message(
                "schedule:run evaluates due tasks and accepts no positional options or --force"
                    .into(),
            ));
        }
        if ctx.options.dry_run {
            return Ok(CommandResult::success("Scheduler configuration validated"));
        }
        let mut signal = None;
        let runs = scheduler
            .run_minute_until(async {
                signal = Some(tokio::signal::ctrl_c().await);
            })
            .await
            .map_err(|error| CommandError::Message(error.to_string()))?;
        let interrupted = match signal {
            Some(Ok(())) => true,
            Some(Err(error)) => {
                return Err(CommandError::Message(format!(
                    "Cannot watch scheduler shutdown: {error}"
                )));
            }
            None => false,
        };
        let mut failed = 0;
        let outcomes: Vec<_> = runs
            .into_iter()
            .map(|run| {
                let status = match run.outcome {
                    TaskRunOutcome::Completed => "completed",
                    TaskRunOutcome::Skipped(_) => "skipped",
                    TaskRunOutcome::Failed(_) => {
                        failed += 1;
                        "failed"
                    }
                    TaskRunOutcome::Cancelled => {
                        failed += 1;
                        "cancelled"
                    }
                };
                json!({"name": run.name, "scheduled_for": run.scheduled_for, "status": status})
            })
            .collect();
        let result = if interrupted {
            CommandResult::failure(AppError::new(
                "SCHEDULE_INTERRUPTED",
                "Scheduler interrupted",
            ))
        } else if failed == 0 {
            CommandResult::success(format!(
                "Evaluated {} scheduled task occurrence(s)",
                outcomes.len()
            ))
        } else {
            CommandResult::failure(AppError::new(
                "SCHEDULE_FAILED",
                format!("{failed} scheduled task occurrence(s) failed or were cancelled"),
            ))
        };
        Ok(result
            .with_data(json!({"runs": outcomes, "failed": failed, "interrupted": interrupted})))
    }
}

pub(crate) struct ScheduleWorkCommand {
    descriptor: CommandDescriptor,
    scheduler: Option<Arc<Scheduler>>,
    running: tokio::sync::Mutex<()>,
}

impl ScheduleWorkCommand {
    pub(crate) fn new(scheduler: Option<Arc<Scheduler>>) -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.schedule_work", "schedule:work")
                .summary("Run the application scheduler until shutdown")
                .category(CommandKind::Utility)
                .build(),
            scheduler,
            running: tokio::sync::Mutex::new(()),
        }
    }
}

#[async_trait]
impl FoundryCommand for ScheduleWorkCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let scheduler = configured(&self.scheduler)?;
        let invalid = || {
            CommandError::Message("Expected schedule:work [--max-time=<1–86400 seconds>]".into())
        };
        let mut args = ctx.args.iter();
        let limit = args
            .next()
            .map(|arg| {
                arg.strip_prefix("--max-time=")
                    .and_then(|seconds| seconds.parse::<u64>().ok())
                    .filter(|seconds| (1..=86_400).contains(seconds))
                    .ok_or_else(invalid)
            })
            .transpose()?;
        if args.next().is_some() || ctx.options.force {
            return Err(invalid());
        }
        if ctx.options.dry_run {
            return Ok(CommandResult::success("Scheduler work prepared"));
        }
        let _running = self
            .running
            .try_lock()
            .map_err(|_| CommandError::Message("Scheduler work is already running".into()))?;
        let mut result = Ok(());
        scheduler
            .work_until(async {
                let deadline = async {
                    if let Some(limit) = limit {
                        tokio::time::sleep(std::time::Duration::from_secs(limit)).await;
                    } else {
                        std::future::pending().await
                    }
                };
                result = tokio::select! {
                    signal = shutdown_signal() => signal,
                    () = deadline => Ok(()),
                };
            })
            .await
            .map_err(|error| CommandError::Message(error.to_string()))?;
        result.map_err(|error| {
            CommandError::Message(format!("Cannot watch scheduler shutdown: {error}"))
        })?;
        Ok(CommandResult::success("Scheduler stopped"))
    }
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::select! {
            signal = tokio::signal::ctrl_c() => signal,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await
}
