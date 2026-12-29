//! Core command executor implementation

use crate::error::ExecutionResult;
use crate::options::{CommandOptions, ExecutionMode};
use crate::output::{OutputCapture, OutputMode};
use crate::registry::CommandRegistry;
use crate::result::ExecutionResult as CommandExecutionResult;
use rf_plugins::{CommandContext, CommandResult, QueueJob};
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info};

/// Programmatic command executor
#[derive(Clone)]
pub struct CommandExecutor {
    registry: Arc<CommandRegistry>,
    context: Option<CommandContext>,
}

impl CommandExecutor {
    /// Create an executor. Supply real application ports with [Self::with_context] before use.
    pub fn new(registry: Arc<CommandRegistry>) -> Self {
        Self {
            registry,
            context: None,
        }
    }

    /// Supply the application's ports and configuration for every invocation.
    pub fn with_context(mut self, context: CommandContext) -> Self {
        self.context = Some(context);
        self
    }

    /// Execute a command envelope previously persisted by the configured queue.
    pub async fn execute_queued(&self, job: QueueJob) -> ExecutionResult<CommandExecutionResult> {
        #[derive(serde::Deserialize)]
        struct Invocation {
            args: Vec<String>,
            options: CommandOptions,
        }
        let Invocation { args, mut options } = serde_json::from_value(job.payload)?;
        options.mode = ExecutionMode::Immediate;
        self.execute_with_options(&job.name, args, options).await
    }

    /// Execute a command by name with arguments
    ///
    /// # Example
    /// ```no_run
    /// # use rf_command_executor::CommandExecutor;
    /// # async fn example(context: rf_plugins::CommandContext) -> Result<(), Box<dyn std::error::Error>> {
    /// # let executor = CommandExecutor::new(std::sync::Arc::new(rf_command_executor::CommandRegistry::new())).with_context(context);
    /// let result = executor.execute("migrate:run", vec!["--force".to_string()]).await?;
    /// println!("Exit code: {}", result.exit_code);
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute(
        &self,
        command_name: &str,
        args: Vec<String>,
    ) -> ExecutionResult<CommandExecutionResult> {
        let options = CommandOptions::new();
        self.execute_with_options(command_name, args, options).await
    }

    /// Execute a command with full options
    ///
    /// # Example
    /// ```no_run
    /// # use rf_command_executor::{CommandExecutor, CommandOptions};
    /// # async fn example(context: rf_plugins::CommandContext) -> Result<(), Box<dyn std::error::Error>> {
    /// # let executor = CommandExecutor::new(std::sync::Arc::new(rf_command_executor::CommandRegistry::new())).with_context(context);
    /// let options = CommandOptions::new()
    ///     .arg("name", "test")
    ///     .flag("verbose")
    ///     .dry_run(true);
    ///
    /// let result = executor.call("make:migration", options).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn call(
        &self,
        command_name: &str,
        options: CommandOptions,
    ) -> ExecutionResult<CommandExecutionResult> {
        let args = options.to_args();
        self.execute_with_options(command_name, args, options).await
    }

    /// Queue a command for later execution
    ///
    /// # Example
    /// ```no_run
    /// # use rf_command_executor::CommandExecutor;
    /// # async fn example(context: rf_plugins::CommandContext) -> Result<(), Box<dyn std::error::Error>> {
    /// # let executor = CommandExecutor::new(std::sync::Arc::new(rf_command_executor::CommandRegistry::new())).with_context(context);
    /// executor.queue("send:notifications", vec!["--user=123".to_string()]).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn queue(&self, command_name: &str, args: Vec<String>) -> ExecutionResult<()> {
        let mut options = CommandOptions::new();
        options.mode = ExecutionMode::Queued;

        self.execute_with_options(command_name, args, options)
            .await?;
        Ok(())
    }

    /// Execute command with full control over options
    async fn execute_with_options(
        &self,
        command_name: &str,
        args: Vec<String>,
        options: CommandOptions,
    ) -> ExecutionResult<CommandExecutionResult> {
        debug!(
            command = command_name,
            argument_count = args.len(),
            "Executing command"
        );

        // Get command from registry
        let command = self.registry.get(command_name)?;

        // Determine output mode
        let output_mode = if options.capture_output || options.capture_errors {
            OutputMode::Capture
        } else {
            OutputMode::PassThrough
        };

        let output_capture = OutputCapture::new(output_mode);

        // Check if should queue
        if options.mode == ExecutionMode::Queued {
            return self
                .queue_command(command_name, args, options, output_capture)
                .await;
        }

        // Execute immediately
        self.execute_immediate(command, args, options, output_capture)
            .await
    }

    /// Execute command immediately
    async fn execute_immediate(
        &self,
        command: Arc<dyn rf_plugins::FoundryCommand>,
        args: Vec<String>,
        options: CommandOptions,
        output_capture: OutputCapture,
    ) -> ExecutionResult<CommandExecutionResult> {
        let start = Instant::now();

        let ctx = self.create_context(&command.descriptor().name, args, &options)?;

        let pass_through = !options.capture_output && !options.capture_errors;
        let result = match command.execute(ctx).await {
            Ok(result) => {
                if let Some(message) = &result.message {
                    if result.status == rf_plugins::CommandStatus::Success
                        && (options.capture_output || pass_through)
                    {
                        output_capture.capture_stdout(message.clone());
                    } else if result.status != rf_plugins::CommandStatus::Success
                        && (options.capture_errors || pass_through)
                    {
                        output_capture.capture_stderr(message.clone());
                    }
                }
                result
            }
            Err(e) => {
                if options.capture_errors || pass_through {
                    output_capture.capture_stderr(e.to_string());
                }
                CommandResult::failure(rf_plugins::AppError::new("EXECUTION_ERROR", e.to_string()))
            }
        };

        let execution_time_ms = start.elapsed().as_millis() as u64;
        let exit_code = if result.status == rf_plugins::CommandStatus::Success {
            0
        } else {
            1
        };

        let exec_result = CommandExecutionResult::new(
            exit_code,
            result,
            output_capture.get_output(),
            execution_time_ms,
        );

        Ok(exec_result)
    }

    /// Queue command for later execution
    async fn queue_command(
        &self,
        command_name: &str,
        args: Vec<String>,
        options: CommandOptions,
        output_capture: OutputCapture,
    ) -> ExecutionResult<CommandExecutionResult> {
        info!("Queueing command: {}", command_name);

        let context = self.create_context(command_name, Vec::new(), &options)?;
        if context.options.dry_run {
            return Err(crate::error::ExecutionError::InvalidArguments(
                "A dry run cannot be queued".into(),
            ));
        }
        let capture_output = options.capture_output || !options.capture_errors;
        context
            .queue
            .dispatch(QueueJob {
                name: command_name.to_owned(),
                payload: serde_json::json!({ "args": args, "options": options }),
                delay_seconds: None,
            })
            .await?;
        if capture_output {
            output_capture
                .capture_stdout(format!("Command '{}' queued for execution", command_name));
        }

        let result = CommandResult::success(format!("Command '{}' queued", command_name));

        Ok(CommandExecutionResult::new(
            0,
            result,
            output_capture.get_output(),
            0,
        ))
    }

    fn create_context(
        &self,
        command_name: &str,
        args: Vec<String>,
        options: &CommandOptions,
    ) -> ExecutionResult<CommandContext> {
        let mut context = self.context.clone().ok_or_else(|| {
            crate::error::ExecutionError::ExecutionFailed(
                "No application command context is configured".into(),
            )
        })?;
        context.args = args;
        context.options.dry_run |= options.dry_run;
        context.options.force |= options.force;
        if let Some(metadata) = context.metadata.as_object_mut() {
            metadata.insert(
                "invocation".into(),
                serde_json::json!({
                    "command": command_name,
                    "args": rf_plugins::audit_arguments(&context.args),
                    "format": context.format,
                    "options": context.options,
                }),
            );
            if !options.metadata.is_null() {
                metadata.insert("executor".into(), options.metadata.clone());
            }
        } else if !options.metadata.is_null() {
            context.metadata = options.metadata.clone();
        }
        Ok(context)
    }

    /// Get the underlying registry
    pub fn registry(&self) -> &Arc<CommandRegistry> {
        &self.registry
    }
}

// TODO: Update tests to use new CommandDescriptor API
// #[cfg(test)]
// mod tests { ... }
