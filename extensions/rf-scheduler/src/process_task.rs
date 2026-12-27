//! Scheduled executables with managed child-process lifecycles.

use crate::Task;
use async_trait::async_trait;
pub use rf_core::process::Process;

/// A scheduled executable whose process group is managed by the scheduler.
pub struct ProcessTask<F> {
    name: String,
    command: F,
}

impl<F> ProcessTask<F>
where
    F: Fn() -> Process + Send + Sync,
{
    /// Register a factory that constructs a fresh argument-safe process for each occurrence.
    pub fn new(name: impl Into<String>, command: F) -> Self {
        Self {
            name: name.into(),
            command,
        }
    }
}

#[async_trait]
impl<F> Task for ProcessTask<F>
where
    F: Fn() -> Process + Send + Sync,
{
    fn name(&self) -> &str {
        &self.name
    }

    async fn run(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let result = (self.command)()
            .managed_tree()
            .output_limit(0)
            .run()
            .await?;
        if !result.status.success() {
            return Err(std::io::Error::other(format!(
                "Scheduled process exited with {}",
                result.status
            ))
            .into());
        }
        Ok(())
    }
}
