use async_trait::async_trait;
use rf_domain::{CommandDescriptor, CommandKind};
use rf_plugins::{
    AppError, CommandContext, CommandError, CommandResult, CommandStatus, DynCommand,
    FoundryCommand,
};
use serde_json::json;

pub struct OptimizeCommand {
    descriptor: CommandDescriptor,
    steps: Vec<DynCommand>,
    registry: Option<crate::registry::WeakRegistry>,
}

impl Default for OptimizeCommand {
    fn default() -> Self {
        Self::new()
    }
}

impl OptimizeCommand {
    pub fn new() -> Self {
        Self {
            descriptor: CommandDescriptor::builder("core.optimize", "optimize")
                .summary("Execute the application's deployment cache commands in order")
                .category(CommandKind::Utility)
                .build(),
            steps: Vec::new(),
            registry: None,
        }
    }

    pub fn with_steps(mut self, steps: Vec<DynCommand>) -> Self {
        self.steps = steps;
        self
    }

    pub(crate) fn with_registry(mut self, registry: crate::registry::WeakRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    fn discover(&self) -> Result<Vec<DynCommand>, CommandError> {
        let Some(registry) = self
            .registry
            .as_ref()
            .and_then(crate::registry::WeakRegistry::upgrade)
        else {
            return Ok(Vec::new());
        };
        let mut steps = Vec::new();
        for name in ["config:cache", "event:cache", "route:cache", "view:cache"] {
            if let Some(command) = registry
                .resolve(name)
                .map_err(|error| CommandError::Message(error.to_string()))?
            {
                if command.descriptor().name == name {
                    steps.push(command);
                }
            }
        }
        Ok(steps)
    }
}

#[async_trait]
impl FoundryCommand for OptimizeCommand {
    fn descriptor(&self) -> &CommandDescriptor {
        &self.descriptor
    }

    async fn execute(&self, ctx: CommandContext) -> Result<CommandResult, CommandError> {
        let discovered;
        let steps = if self.steps.is_empty() {
            discovered = self.discover()?;
            &discovered
        } else {
            &self.steps
        };
        if steps.is_empty() {
            return Err(CommandError::Message(
                "No deployment cache commands are configured".into(),
            ));
        }
        if !ctx.args.is_empty() {
            return Err(CommandError::Message(
                "Unsupported optimize argument".into(),
            ));
        }
        if ctx.options.dry_run {
            let steps: Vec<_> = steps.iter().map(|step| &step.descriptor().name).collect();
            return Ok(CommandResult::success("Deployment cache commands prepared")
                .with_data(json!({"steps": steps, "dry_run": true})));
        }
        let mut completed = Vec::new();
        for step in steps {
            let name = &step.descriptor().name;
            let mut context = ctx.clone();
            if let Some(invocation) = context
                .metadata
                .get_mut("invocation")
                .and_then(|value| value.as_object_mut())
            {
                invocation.insert("command".into(), json!(name));
            }
            match step.execute(context).await {
                Ok(result) if result.status == CommandStatus::Success => {
                    completed.push(name.clone())
                }
                Ok(_) | Err(_) => {
                    return Ok(CommandResult::failure(AppError::new(
                        "OPTIMIZE_FAILED",
                        format!("Optimization stopped at {name}"),
                    ))
                    .with_data(json!({"completed": completed, "failed": name})));
                }
            }
        }
        Ok(
            CommandResult::success("Deployment cache commands completed")
                .with_data(json!({"completed": completed, "dry_run": ctx.options.dry_run})),
        )
    }
}
