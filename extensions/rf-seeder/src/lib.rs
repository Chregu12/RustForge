//! # rf-seeder
//!
//! Database seeding for RustForge - Laravel-style seeders.
//!
//! ## Example
//!
//! ```rust,ignore
//! use rf_seeder::{Seeder, SeederRunner};
//!
//! struct UserSeeder;
//!
//! #[async_trait::async_trait]
//! impl Seeder for UserSeeder {
//!     async fn run(&self) -> Result<(), SeederError> {
//!         // Insert seed data
//!         Ok(())
//!     }
//! }
//! ```

use async_trait::async_trait;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

/// Error type for seeder operations
#[derive(Debug, Clone)]
pub struct SeederError {
    pub message: String,
}

impl std::fmt::Display for SeederError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "SeederError: {}", self.message)
    }
}

impl std::error::Error for SeederError {}

impl SeederError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Trait for database seeders - Laravel style
#[async_trait]
pub trait Seeder: Send + Sync {
    /// Run the seeder
    async fn run(&self) -> Result<(), SeederError>;

    /// Get the seeder name
    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    /// Seeders that should run before this one
    fn depends_on(&self) -> Vec<&str> {
        vec![]
    }
}

/// Seeder runner that manages and executes seeders
pub struct SeederRunner {
    seeders: BTreeMap<String, Arc<dyn Seeder>>,
    executed: Vec<String>,
}

impl Default for SeederRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl SeederRunner {
    /// Create a new seeder runner
    pub fn new() -> Self {
        Self {
            seeders: BTreeMap::new(),
            executed: Vec::new(),
        }
    }

    /// Register a seeder
    pub fn register<S: Seeder + 'static>(&mut self, seeder: S) -> &mut Self {
        let name = seeder.name().to_string();
        self.seeders.insert(name, Arc::new(seeder));
        self
    }

    /// Run all registered seeders
    pub async fn run_all(&mut self) -> Result<(), SeederError> {
        let names: Vec<String> = self.seeders.keys().cloned().collect();
        self.run_selected(names.iter().map(String::as_str)).await
    }

    /// Run a specific seeder by name
    pub fn run_seeder<'a>(
        &'a mut self,
        name: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SeederError>> + Send + 'a>>
    {
        Box::pin(async move { self.run_selected([name]).await })
    }

    /// Validate the complete dependency graph and run selected seeders in
    /// dependency order. Successful seeders are skipped on retry.
    pub async fn run_selected<'a>(
        &mut self,
        names: impl IntoIterator<Item = &'a str> + Send,
    ) -> Result<(), SeederError> {
        let executed = self.executed.iter().map(String::as_str).collect();
        let plan = plan(names, executed, |name| {
            self.seeders.get(name).map(|seeder| seeder.depends_on())
        })?;
        for name in plan {
            tracing::info!("Running seeder: {}", name);
            self.seeders[&name].run().await?;
            self.executed.push(name);
        }
        Ok(())
    }

    /// Get list of executed seeders
    pub fn executed(&self) -> &[String] {
        &self.executed
    }

    /// Reset executed state (for re-running)
    pub fn reset(&mut self) {
        self.executed.clear();
    }
}

/// A seeder that uses an application-supplied context, such as a migration
/// transaction or a test fixture connection.
#[async_trait]
pub trait ContextSeeder<C>: Send + Sync {
    async fn run(&self, context: &C) -> Result<(), SeederError>;

    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    fn depends_on(&self) -> Vec<&str> {
        Vec::new()
    }
}

/// Run named seeders against the same caller-owned context. Every invocation
/// plans a new run, so a rolled-back transaction can be retried.
pub struct ContextSeeders<C> {
    seeders: BTreeMap<String, Arc<dyn ContextSeeder<C>>>,
}

impl<C: Sync> ContextSeeders<C> {
    pub fn new() -> Self {
        Self {
            seeders: BTreeMap::new(),
        }
    }

    pub fn register<S: ContextSeeder<C> + 'static>(&mut self, seeder: S) -> &mut Self {
        self.seeders
            .insert(seeder.name().to_owned(), Arc::new(seeder));
        self
    }

    pub async fn run_all(&self, context: &C) -> Result<Vec<String>, SeederError> {
        self.run_selected(context, self.seeders.keys().map(String::as_str))
            .await
    }

    pub async fn run_selected<'a>(
        &self,
        context: &C,
        names: impl IntoIterator<Item = &'a str> + Send,
    ) -> Result<Vec<String>, SeederError> {
        let plan = plan(names, HashSet::new(), |name| {
            self.seeders.get(name).map(|seeder| seeder.depends_on())
        })?;
        for name in &plan {
            self.seeders[name].run(context).await?;
        }
        Ok(plan)
    }
}

impl<C: Sync> Default for ContextSeeders<C> {
    fn default() -> Self {
        Self::new()
    }
}

fn plan<'a, 's>(
    names: impl IntoIterator<Item = &'a str>,
    completed: HashSet<&str>,
    dependencies: impl Fn(&str) -> Option<Vec<&'s str>>,
) -> Result<Vec<String>, SeederError> {
    enum Visit<'a> {
        Enter(&'a str),
        Leave(&'a str),
    }

    let mut ready: HashSet<String> = completed.into_iter().map(str::to_owned).collect();
    let mut visited = Vec::new();
    let mut visiting = HashSet::new();
    for name in names {
        let mut stack = vec![Visit::Enter(name)];
        while let Some(next) = stack.pop() {
            match next {
                Visit::Enter(name) if ready.contains(name) => {}
                Visit::Enter(name) => {
                    if !visiting.insert(name) {
                        return Err(SeederError::new(format!(
                            "Seeder dependency cycle at '{name}'"
                        )));
                    }
                    let children = dependencies(name)
                        .ok_or_else(|| SeederError::new(format!("Seeder '{name}' not found")))?;
                    stack.push(Visit::Leave(name));
                    stack.extend(children.into_iter().rev().map(Visit::Enter));
                }
                Visit::Leave(name) => {
                    visiting.remove(name);
                    ready.insert(name.to_owned());
                    visited.push(name.to_owned());
                }
            }
        }
    }
    Ok(visited)
}

/// Database seeder trait for calling other seeders
#[async_trait]
pub trait DatabaseSeeder: Seeder {
    /// Call another seeder
    async fn call<S: Seeder + Default + 'static>(&self) -> Result<(), SeederError> {
        let seeder = S::default();
        seeder.run().await
    }
}

/// Factory trait for generating fake data
pub trait Factory {
    type Model;

    /// Create a single instance
    fn make(&self) -> Self::Model;

    /// Create multiple instances
    fn count(&self, n: usize) -> Vec<Self::Model> {
        (0..n).map(|_| self.make()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestSeeder;

    #[async_trait]
    impl Seeder for TestSeeder {
        async fn run(&self) -> Result<(), SeederError> {
            Ok(())
        }

        fn name(&self) -> &str {
            "TestSeeder"
        }
    }

    #[tokio::test]
    async fn test_seeder_runner() {
        let mut runner = SeederRunner::new();
        runner.register(TestSeeder);

        let result = runner.run_all().await;
        assert!(result.is_ok());
        assert_eq!(runner.executed().len(), 1);
    }

    #[tokio::test]
    async fn test_seeder_reset() {
        let mut runner = SeederRunner::new();
        runner.register(TestSeeder);

        runner.run_all().await.unwrap();
        assert_eq!(runner.executed().len(), 1);

        runner.reset();
        assert_eq!(runner.executed().len(), 0);
    }
}
