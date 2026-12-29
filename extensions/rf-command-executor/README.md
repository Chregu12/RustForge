# rf-command-executor

Run a registered Foundry command with the application's existing ports and configuration.

```rust
use rf_command_executor::{CommandExecutor, CommandRegistry};
use rf_plugins::CommandContext;
use std::sync::Arc;

async fn retry_reports(registry: Arc<CommandRegistry>, context: CommandContext) -> anyhow::Result<()> {
    let executor = CommandExecutor::new(registry).with_context(context);
    let result = executor
        .execute("queue:failed", vec!["--queue=reports".into(), "--retry".into()])
        .await?;
    anyhow::ensure!(result.exit_code == 0, "Retry failed: {}", result.stderr());
    Ok(())
}
```

Build the context with `FoundryApp::command_context` or supply your own `CommandContext`. Register each handler under the name passed to the executor.

`queue` submits the command and its arguments through the provided `QueuePort`. A consumer calls `execute_queued` and uses the result's exit code to decide whether to acknowledge the job. Use a durable queue port and a running consumer for execution across processes. An invocation's arguments and options are persisted in the queue payload.

See the [console contract and tests](../../docs/LARAVEL_13_COMMANDS.md).
