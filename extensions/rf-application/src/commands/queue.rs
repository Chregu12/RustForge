use async_trait::async_trait;
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{CommandContext, CommandError, CommandResult, FoundryCommand};
use rf_queue::{WorkOutcome, Worker};
use serde_json::json;
use std::{sync::Arc, time::Duration};

pub struct QueueWorkCommand {
    descriptor: CommandDescriptor,
    worker: Option<Arc<Worker>>,
}

impl Default for QueueWorkCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl QueueWorkCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.queue_work", "queue:work")
                .summary("Process jobs using the configured queue worker")
                .category(CommandKind::Runtime)
                .build(),
            worker: None,
        }
    }

    pub fn with_worker(mut self, worker: Arc<Worker>) -> Self {
        self.worker = Some(worker);
        self
    }
}

#[async_trait]
impl FoundryCommand for QueueWorkCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let worker = self.worker.as_ref().ok_or_else(|| {
            CommandError::Message("No queue worker is configured for this application".into())
        })?;
        let mut lifetime = 300;
        let mut once = false;
        let mut stop_when_empty = false;
        for argument in &ctx.args {
            match argument.as_str() {
                "--once" => once = true,
                "--stop-when-empty" => stop_when_empty = true,
                value if value.starts_with("--timeout=") => {
                    lifetime = value[10..]
                        .parse::<u64>()
                        .ok()
                        .filter(|seconds| (1..=86_400).contains(seconds))
                        .ok_or_else(|| {
                            CommandError::Message(
                                "Queue worker lifetime must be 1–86400 seconds".into(),
                            )
                        })?;
                }
                _ => {
                    return Err(CommandError::Message(
                        "Unsupported queue:work argument".into(),
                    ))
                }
            }
        }
        if ctx.options.dry_run {
            return Ok(CommandResult::success(
                "Queue worker configuration validated",
            ));
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(lifetime);
        let shutdown = tokio::signal::ctrl_c();
        tokio::pin!(shutdown);
        let mut counts = [0u64; 3];
        loop {
            // Finish active work using the worker's own timeouts. Stop before the next claim.
            tokio::select! {
                biased;
                signal = &mut shutdown => {
                    signal.map_err(|error| CommandError::Message(format!("Cannot watch worker shutdown: {error}")))?;
                    break;
                }
                _ = tokio::time::sleep_until(deadline) => break,
                _ = tokio::task::yield_now() => {}
            }
            let outcome = worker
                .work_once_outcome()
                .await
                .map_err(|error| CommandError::Message(error.to_string()))?;
            match outcome {
                Some(WorkOutcome::Completed) => counts[0] += 1,
                Some(WorkOutcome::Retried) => counts[1] += 1,
                Some(WorkOutcome::Failed) => counts[2] += 1,
                None if stop_when_empty => break,
                None if !once => tokio::time::sleep(Duration::from_millis(100)).await,
                None => {}
            }
            if once {
                break;
            }
        }
        let discarded = worker.discarded_jobs();
        let message = discarded.map_or_else(
            || "Queue worker stopped".to_owned(),
            |count| format!("Queue worker stopped. This connection has discarded {count} job(s)"),
        );
        Ok(CommandResult::success(message).with_data(json!({
            "jobs_processed": counts[0], "jobs_retried": counts[1], "jobs_failed": counts[2],
            "timeout_seconds": lifetime, "jobs_discarded": discarded,
        })))
    }
}
