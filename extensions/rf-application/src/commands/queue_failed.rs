use async_trait::async_trait;
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{CommandContext, CommandError, CommandResult, FoundryCommand};
use rf_queue::DatabaseQueue;
use serde_json::json;
use std::{fmt::Write, sync::Arc};

pub struct QueueFailedCommand {
    descriptor: CommandDescriptor,
    queue: Option<Arc<DatabaseQueue>>,
}

impl Default for QueueFailedCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl QueueFailedCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.queue_failed", "queue:failed")
                .summary("List or replay failed jobs from the configured database queue")
                .category(CommandKind::Utility)
                .build(),
            queue: None,
        }
    }

    pub fn with_database_queue(mut self, queue: Arc<DatabaseQueue>) -> Self {
        self.queue = Some(queue);
        self
    }
}

#[async_trait]
impl FoundryCommand for QueueFailedCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let queue = self.queue.as_ref().ok_or_else(|| {
            CommandError::Message("No database failed-job store is configured".into())
        })?;
        let mut limit = 10;
        let mut retry = false;
        let mut scope = None;
        let mut json_output = false;
        for argument in &ctx.args {
            match argument.as_str() {
                "--retry" => retry = true,
                "--format=json" | "--json" => json_output = true,
                value if value.starts_with("--queue=") && value.len() > 8 => {
                    scope = Some(&value[8..])
                }
                value if value.starts_with("--limit=") => {
                    limit = value[8..]
                        .parse::<usize>()
                        .ok()
                        .filter(|limit| (1..=10_000).contains(limit))
                        .ok_or_else(|| {
                            CommandError::Message("Failed-job limit must be 1–10000".into())
                        })?;
                }
                _ => {
                    return Err(CommandError::Message(
                        "Unsupported queue:failed argument".into(),
                    ))
                }
            }
        }
        let entries = queue
            .list_failed(scope)
            .await
            .map_err(|error| CommandError::Message(error.to_string()))?;
        let total = entries.len();
        let mut retried = 0;
        let mut jobs = Vec::new();
        let mut rows = String::new();
        for entry in entries.into_iter().take(limit) {
            if retry && !ctx.options.dry_run {
                retried += queue
                    .retry_failed(Some(entry.id), scope)
                    .await
                    .map_err(|error| {
                        CommandError::Message(format!(
                            "Replay stopped after {retried} job(s): {error}"
                        ))
                    })?;
            }
            if !retry {
                let name: String = entry.queue.chars().filter(|ch| !ch.is_control()).collect();
                let connection: String = entry
                    .connection
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .collect();
                let _ = write!(
                    rows,
                    "\n{}  {connection}/{name}  {}",
                    entry.id, entry.failed_at
                );
            }
            jobs.push(json!({"id": entry.id, "queue": entry.queue, "connection": entry.connection, "failed_at": entry.failed_at}));
        }
        let mut message = if retry && ctx.options.dry_run {
            format!("Prepared replay of {} failed job(s)", jobs.len())
        } else if retry {
            format!("Replayed {retried} failed job(s)")
        } else {
            format!("{total} failed job(s){rows}")
        };
        let data = json!({
            "total": total, "limit": limit, "jobs": jobs, "retried": retried, "dry_run": ctx.options.dry_run,
        });
        if json_output {
            message = serde_json::to_string_pretty(&data)
                .map_err(|error| CommandError::Message(error.to_string()))?;
        }
        Ok(CommandResult::success(message).with_data(data))
    }
}

pub(crate) struct QueueRetryCommand {
    descriptor: CommandDescriptor,
    queue: Option<Arc<DatabaseQueue>>,
}

impl QueueRetryCommand {
    pub(crate) fn new(queue: Option<Arc<DatabaseQueue>>) -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.queue_retry", "queue:retry")
                .summary("Replay a failed database job or all failures in the selected queue")
                .category(CommandKind::Utility)
                .build(),
            queue,
        }
    }
}

#[async_trait]
impl FoundryCommand for QueueRetryCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let queue = self.queue.as_ref().ok_or_else(|| {
            CommandError::Message("No database failed-job store is configured".into())
        })?;
        let invalid = || {
            CommandError::Message("Expected queue:retry <positive ID|all> [--queue=<name>]".into())
        };
        let mut args = ctx.args.iter();
        let target = args.next().ok_or_else(invalid)?;
        let id = if target == "all" {
            None
        } else {
            Some(
                target
                    .parse::<i64>()
                    .ok()
                    .filter(|id| *id > 0)
                    .ok_or_else(invalid)?,
            )
        };
        let scope = args
            .next()
            .map(|argument| {
                argument
                    .strip_prefix("--queue=")
                    .filter(|queue| !queue.trim().is_empty())
                    .ok_or_else(invalid)
            })
            .transpose()?;
        if args.next().is_some() {
            return Err(invalid());
        }
        let count = if ctx.options.dry_run {
            queue
                .list_failed(scope)
                .await
                .map_err(|error| CommandError::Message(error.to_string()))?
                .iter()
                .filter(|entry| id.is_none_or(|id| entry.id == id))
                .count() as u64
        } else {
            queue
                .retry_failed(id, scope)
                .await
                .map_err(|error| CommandError::Message(error.to_string()))?
        };
        if id.is_some() && count == 0 {
            return Err(CommandError::Message("No matching failed job".into()));
        }
        let message = if ctx.options.dry_run {
            format!("Prepared replay of {count} failed job(s)")
        } else {
            format!("Replayed {count} failed job(s)")
        };
        Ok(CommandResult::success(message).with_data(
            json!({"matched": count, "retried": if ctx.options.dry_run { 0 } else { count }}),
        ))
    }
}
