//! Local deployment tasks, ordered stories and mutually authenticated remote agents.
//!
//! Remote agents accept named tasks over pure ML-KEM TLS 1.3. Local task
//! definitions stay on the executing host. OpenSSH is an explicit external
//! integration with its own independent transport policy.
//!
//! ```no_run
//! use rf_envoy::Envoy;
//! # #[tokio::main]
//! # async fn main() -> Result<(), rf_envoy::EnvoyError> {
//! let envoy = Envoy::from_file("Envoy.toml")?;
//! for result in envoy.run("check").await? {
//!     assert!(result.success);
//! }
//! # Ok(())
//! # }
//! ```

use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use thiserror::Error;

pub mod agent;
pub mod notification;
pub mod runner;
pub mod server;
pub mod ssh;
pub mod task;
pub mod template;

pub use notification::{NotificationChannel, Notifier};
pub use runner::TaskRunner;
pub use server::{Server, ServerConfig};
pub use task::{Task, TaskBuilder, TaskDefinition};
pub use template::TemplateEngine;

/// Envoy error types
#[derive(Debug, Error)]
pub enum EnvoyError {
    #[error("Deployment connection error: {0}")]
    ConnectionError(String),

    #[error("Task execution error: {0}")]
    ExecutionError(String),

    #[error("Task not found: {0}")]
    TaskNotFound(String),

    #[error("Server not found: {0}")]
    ServerNotFound(String),

    #[error("Configuration error: {0}")]
    ConfigError(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("Template error: {0}")]
    TemplateError(String),

    #[error("Notification error: {0}")]
    NotificationError(String),
}

pub type EnvoyResult<T> = Result<T, EnvoyError>;

/// Task execution result
#[derive(Debug, Clone)]
pub struct TaskResult {
    /// Task name
    pub task: String,
    /// Server that ran the task
    pub server: String,
    /// Whether the task succeeded
    pub success: bool,
    /// Exit code
    pub exit_code: i32,
    /// Standard output
    pub stdout: String,
    /// Standard error
    pub stderr: String,
    /// Execution duration
    pub duration: std::time::Duration,
}

/// Main Envoy instance
pub struct Envoy {
    servers: HashMap<String, Server>,
    agents: HashMap<String, agent::Target>,
    tasks: HashMap<String, TaskDefinition>,
    stories: HashMap<String, Vec<String>>,
    variables: HashMap<String, String>,
    notifiers: Vec<Arc<dyn Notifier + Send + Sync>>,
    before_hooks: Vec<String>,
    after_hooks: Vec<String>,
    arguments: Vec<String>,
    known_hosts: Option<PathBuf>,
    confirmed: bool,
}

impl Envoy {
    /// Create a new Envoy instance
    pub fn new() -> Self {
        Self {
            servers: HashMap::new(),
            agents: HashMap::new(),
            tasks: HashMap::new(),
            stories: HashMap::new(),
            variables: HashMap::new(),
            notifiers: Vec::new(),
            before_hooks: Vec::new(),
            after_hooks: Vec::new(),
            arguments: Vec::new(),
            known_hosts: None,
            confirmed: false,
        }
    }

    /// Load configuration from a file
    pub fn from_file(path: impl Into<PathBuf>) -> EnvoyResult<Self> {
        let path = path.into();
        let content = std::fs::read_to_string(&path)?;

        let config: EnvoyConfig =
            toml::from_str(&content).map_err(|e| EnvoyError::ConfigError(e.to_string()))?;

        let mut envoy = Self::new();
        envoy.before_hooks = config.before;
        envoy.after_hooks = config.after;
        envoy.variables = config.variables;

        // Load servers
        for (name, host) in config.servers {
            let mut server = match host {
                ServerEntry::Short(host) => Server::new(host),
                ServerEntry::Detailed(server) => Server::from(server),
            };
            if let Some(identity) = server.identity_file.take() {
                server.identity_file = Some(
                    path.parent()
                        .unwrap_or_else(|| std::path::Path::new("."))
                        .join(identity),
                );
            }
            envoy.servers.insert(name, server);
        }

        for (name, remote) in config.agents {
            if envoy.servers.contains_key(&name) {
                return Err(EnvoyError::ConfigError(format!(
                    "duplicate destination '{name}'"
                )));
            }
            let base = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            envoy
                .agents
                .insert(name, agent::Target::load(remote, base)?);
        }

        // Load tasks
        for (name, task_config) in config.tasks {
            let mut task = TaskDefinition::new(&name);
            task.servers = task_config.servers;
            task.commands = task_config.commands;
            task.parallel = task_config.parallel.unwrap_or(false);
            task.confirm = task_config.confirm;
            task.once = task_config.once;
            task.hidden = task_config.hidden;
            envoy.tasks.insert(name, task);
        }

        // Load stories
        if let Some(stories) = config.stories {
            for (name, story_config) in stories {
                envoy.stories.insert(name, story_config.tasks);
            }
        }

        Ok(envoy)
    }

    /// Add a server
    pub fn server(mut self, name: impl Into<String>, server: Server) -> Self {
        self.servers.insert(name.into(), server);
        self
    }

    /// Allow the configured external SSH servers for this invocation only.
    /// External OpenSSH owns its key exchange and cannot enforce pure ML-KEM.
    #[must_use]
    pub fn allow_external_ssh(mut self) -> Self {
        for server in self.servers.values_mut() {
            *server = server.clone().allow_external_ssh();
        }
        self
    }

    /// Define a task
    pub fn task<F>(mut self, name: impl Into<String>, builder: F) -> Self
    where
        F: FnOnce(TaskBuilder) -> TaskBuilder,
    {
        let name = name.into();
        let task_builder = TaskBuilder::new(&name);
        let task = builder(task_builder).build();
        self.tasks.insert(name, task);
        self
    }

    /// Define a story (sequence of tasks)
    pub fn story(mut self, name: impl Into<String>, tasks: Vec<&str>) -> Self {
        self.stories.insert(
            name.into(),
            tasks.into_iter().map(|s| s.to_string()).collect(),
        );
        self
    }

    /// Set a variable
    pub fn variable(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.variables.insert(name.into(), value.into());
        self
    }

    /// Add a notifier
    pub fn notify(mut self, notifier: Arc<dyn Notifier + Send + Sync>) -> Self {
        self.notifiers.push(notifier);
        self
    }

    /// Add a before hook
    pub fn before(mut self, task: impl Into<String>) -> Self {
        self.before_hooks.push(task.into());
        self
    }

    /// Add an after hook
    pub fn after(mut self, task: impl Into<String>) -> Self {
        self.after_hooks.push(task.into());
        self
    }

    /// Run a task
    pub fn options(
        mut self,
        arguments: Vec<String>,
        known_hosts: Option<PathBuf>,
        confirmed: bool,
    ) -> Self {
        self.arguments = arguments;
        self.known_hosts = known_hosts;
        self.confirmed = confirmed;
        self
    }

    pub async fn run(&self, task_name: &str) -> EnvoyResult<Vec<TaskResult>> {
        let names = self.stories.get(task_name).map(Vec::as_slice);
        let single = [task_name.to_owned()];
        let names = names.unwrap_or(&single);
        if names.is_empty() {
            return Err(EnvoyError::ConfigError("empty story".into()));
        }
        for name in self
            .before_hooks
            .iter()
            .chain(names)
            .chain(&self.after_hooks)
        {
            let task = self
                .tasks
                .get(name)
                .ok_or_else(|| EnvoyError::TaskNotFound(name.clone()))?;
            if task.confirm && !self.confirmed {
                return Err(EnvoyError::ConfigError(format!(
                    "task '{name}' requires explicit confirmation"
                )));
            }
            let remote = task
                .servers
                .iter()
                .filter(|name| self.agents.contains_key(*name))
                .count();
            if remote != 0 {
                if remote != task.servers.len()
                    || !task.commands.is_empty()
                    || !self.arguments.is_empty()
                    || !agent::valid_name(name)
                {
                    return Err(EnvoyError::ConfigError(format!(
                        "agent task '{name}' only accepts a name and agent destinations. Commands belong on the agent"
                    )));
                }
                continue;
            }
            if task.commands.is_empty() {
                return Err(EnvoyError::ConfigError(format!(
                    "task '{name}' requires commands"
                )));
            }
            for server in &task.servers {
                self.servers
                    .get(server)
                    .ok_or_else(|| EnvoyError::ServerNotFound(server.clone()))?
                    .validate()?;
            }
        }

        let mut results = Vec::new();
        for name in names {
            let completed = self.run_task(name).await?;
            let failed = completed.iter().any(|result| !result.success);
            results.extend(completed);
            if failed {
                break;
            }
        }
        Ok(results)
    }

    /// Run a single task
    async fn run_task(&self, task_name: &str) -> EnvoyResult<Vec<TaskResult>> {
        let task = self
            .tasks
            .get(task_name)
            .ok_or_else(|| EnvoyError::TaskNotFound(task_name.to_string()))?;

        // Run before hooks
        for hook in &self.before_hooks {
            if let Some(hook_task) = self.tasks.get(hook) {
                let results = self.execute_task(hook_task).await?;
                if results.iter().any(|result| !result.success) {
                    return Ok(results);
                }
            }
        }

        // Notify start
        for notifier in &self.notifiers {
            let _ = notifier.on_start(task_name).await;
        }

        // Execute main task
        let results = self.execute_task(task).await?;

        // Check success
        let all_success = results.iter().all(|r| r.success);

        // Notify completion
        for notifier in &self.notifiers {
            if all_success {
                let _ = notifier.on_success(task_name, &results).await;
            } else {
                let _ = notifier.on_failure(task_name, &results).await;
            }
        }

        // Run after hooks after a successful task.
        if !all_success {
            return Ok(results);
        }
        for hook in &self.after_hooks {
            if let Some(hook_task) = self.tasks.get(hook) {
                let results = self.execute_task(hook_task).await?;
                if results.iter().any(|result| !result.success) {
                    return Ok(results);
                }
            }
        }

        Ok(results)
    }

    /// Execute a task on its servers
    async fn execute_task(&self, task: &TaskDefinition) -> EnvoyResult<Vec<TaskResult>> {
        use futures::{stream, StreamExt};

        let template = TemplateEngine::new(self.variables.clone());
        let commands = task
            .commands
            .iter()
            .map(|command| template.render(command))
            .collect::<Result<Vec<_>, _>>()?;
        if task.servers.is_empty() {
            let mut local = runner::run_local_with_args(&commands, &self.arguments).await?;
            local.task.clone_from(&task.name);
            return Ok(vec![local]);
        }
        let count = if task.once { 1 } else { task.servers.len() };
        let mut pending = stream::iter(task.servers.iter().take(count).map(|name| {
            let commands = &commands;
            async move {
                if let Some(agent) = self.agents.get(name) {
                    return agent.run(&task.name, name, self.confirmed).await;
                }
                TaskRunner::new(self.servers[name].clone())
                    .arguments(self.arguments.clone())
                    .known_hosts(self.known_hosts.clone())
                    .run(&task.name, commands, name)
                    .await
            }
        }))
        .buffer_unordered(if task.parallel { count.min(16) } else { 1 });
        let mut results = Vec::new();
        while let Some(result) = pending.next().await {
            let result = result?;
            let success = result.success;
            results.push(result);
            if !success {
                break;
            }
        }
        Ok(results)
    }

    /// List all available tasks
    pub fn list_tasks(&self) -> Vec<&str> {
        self.tasks
            .values()
            .filter(|task| !task.hidden)
            .map(|task| task.name.as_str())
            .collect()
    }

    /// List all available stories
    pub fn list_stories(&self) -> Vec<&str> {
        self.stories.keys().map(|s| s.as_str()).collect()
    }

    /// List all servers
    pub fn list_servers(&self) -> Vec<&str> {
        self.servers
            .keys()
            .chain(self.agents.keys())
            .map(String::as_str)
            .collect()
    }
}

impl Default for Envoy {
    fn default() -> Self {
        Self::new()
    }
}

/// Configuration file structure
#[derive(Debug, Deserialize)]
struct EnvoyConfig {
    #[serde(default)]
    servers: HashMap<String, ServerEntry>,
    #[serde(default)]
    agents: HashMap<String, agent::Endpoint>,
    tasks: HashMap<String, TaskConfig>,
    stories: Option<HashMap<String, StoryConfig>>,
    #[serde(default)]
    before: Vec<String>,
    #[serde(default)]
    after: Vec<String>,
    #[serde(default)]
    variables: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ServerEntry {
    Short(String),
    Detailed(ServerConfig),
}

#[derive(Debug, Deserialize)]
struct TaskConfig {
    #[serde(default)]
    servers: Vec<String>,
    #[serde(default)]
    commands: Vec<String>,
    parallel: Option<bool>,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    once: bool,
    #[serde(default)]
    hidden: bool,
}

#[derive(Debug, Deserialize)]
struct StoryConfig {
    tasks: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_envoy_creation() {
        let envoy = Envoy::new()
            .server("production", Server::new("deploy@example.com"))
            .variable("branch", "main");

        assert_eq!(envoy.servers.len(), 1);
        assert_eq!(envoy.variables.get("branch"), Some(&"main".to_string()));
    }

    #[test]
    fn test_task_definition() {
        let envoy = Envoy::new()
            .server("production", Server::new("deploy@example.com"))
            .task("deploy", |t| {
                t.on("production")
                    .run("git pull")
                    .run("cargo build --release")
            });

        assert!(envoy.tasks.contains_key("deploy"));
    }

    #[test]
    fn test_story_definition() {
        let envoy = Envoy::new().story("full-deploy", vec!["pull", "build", "restart"]);

        assert!(envoy.stories.contains_key("full-deploy"));
        assert_eq!(envoy.stories.get("full-deploy").unwrap().len(), 3);
    }
}
