//! Database seeding for tests and development
//!
//! Seeders provide a way to populate databases with sample data for testing
//! and development environments. Supports dependency ordering, conditional execution,
//! and progress tracking.
//!
//! # Example
//!
//! ```rust
//! use rf_testing::{Seeder, SeederRunner, SeederError};
//! use async_trait::async_trait;
//!
//! struct UserSeeder;
//!
//! #[async_trait]
//! impl Seeder for UserSeeder {
//!     fn name(&self) -> &str {
//!         "UserSeeder"
//!     }
//!
//!     async fn run(&self) -> Result<(), SeederError> {
//!         // Create users
//!         Ok(())
//!     }
//! }
//!
//! # async fn example() {
//! let runner = SeederRunner::new()
//!     .add_seeder(Box::new(UserSeeder));
//!
//! runner.run_all().await.unwrap();
//! # }
//! ```

use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use thiserror::Error;

/// Seeder errors
#[derive(Debug, Error)]
pub enum SeederError {
    #[error("Database error: {0}")]
    DatabaseError(String),

    #[error("Seeder failed: {0}")]
    SeederFailed(String),

    #[error("Seeder not found: {0}")]
    SeederNotFound(String),

    #[error("Dependency error: {0}")]
    DependencyError(String),

    #[error("Generic error: {0}")]
    GenericError(String),
}

impl From<Box<dyn std::error::Error + Send + Sync>> for SeederError {
    fn from(err: Box<dyn std::error::Error + Send + Sync>) -> Self {
        SeederError::GenericError(err.to_string())
    }
}

/// Seeder trait for populating test data
///
/// Implement this trait to create custom seeders that can populate your database
/// with test or development data.
#[async_trait]
pub trait Seeder: Send + Sync {
    /// Get the seeder name (used for identification and logging)
    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    /// Run the seeder
    async fn run(&self) -> Result<(), SeederError>;

    /// Check if the seeder should run (optional)
    ///
    /// Override this to add conditional logic for seeder execution
    async fn should_run(&self) -> bool {
        true
    }

    /// Dependencies that must run before this seeder
    fn dependencies(&self) -> Vec<&str> {
        Vec::new()
    }
}

/// Resolve the whole dependency graph before any seeder can write data.
/// A fresh plan per invocation makes retries independent. An explicit stack
/// handles deep dependency graphs without recursive futures.
fn plan<'a>(
    available: impl IntoIterator<Item = &'a dyn Seeder>,
    requested: &[&str],
) -> Result<Vec<&'a dyn Seeder>, SeederError> {
    let mut registry = HashMap::new();
    for seeder in available {
        if registry.insert(seeder.name(), seeder).is_some() {
            return Err(SeederError::DependencyError(format!(
                "Duplicate seeder {}",
                seeder.name()
            )));
        }
    }
    let lookup = |name: &str| {
        registry
            .get(name)
            .copied()
            .ok_or_else(|| SeederError::SeederNotFound(name.to_owned()))
    };
    let mut order = Vec::new();
    let mut active = HashSet::new();
    let mut complete = HashSet::new();
    for root in requested {
        let mut stack = vec![(lookup(root)?, false)];
        while let Some((seeder, exiting)) = stack.pop() {
            let name = seeder.name();
            if exiting {
                active.remove(name);
                complete.insert(name);
                order.push(seeder);
            } else if !complete.contains(name) {
                if !active.insert(name) {
                    return Err(SeederError::DependencyError(format!(
                        "Cycle at seeder {name}"
                    )));
                }
                stack.push((seeder, true));
                for dependency in seeder.dependencies().into_iter().rev() {
                    stack.push((lookup(dependency)?, false));
                }
            }
        }
    }
    Ok(order)
}

async fn execute(order: Vec<&dyn Seeder>) -> Result<(), SeederError> {
    for seeder in order {
        if seeder.should_run().await {
            println!("Running seeder {}", seeder.name());
            seeder.run().await?;
        }
    }
    Ok(())
}

/// Runs seeders in dependency order, once per invocation.
#[derive(Default)]
pub struct SeederRunner {
    seeders: HashMap<String, Arc<dyn Seeder>>,
}

impl SeederRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a seeder by name.
    pub fn add_seeder(mut self, seeder: Box<dyn Seeder>) -> Self {
        self.seeders
            .insert(seeder.name().to_owned(), Arc::from(seeder));
        self
    }

    pub fn add_seeders(self, seeders: Vec<Box<dyn Seeder>>) -> Self {
        seeders.into_iter().fold(self, Self::add_seeder)
    }

    /// Validate the graph before running all seeders.
    pub async fn run_all(&self) -> Result<(), SeederError> {
        execute(plan(
            self.seeders.values().map(AsRef::as_ref),
            &self.seeder_names(),
        )?)
        .await
    }

    /// Run a specific seeder and its dependencies.
    pub async fn run_one(&self, name: &str) -> Result<(), SeederError> {
        execute(plan(self.seeders.values().map(AsRef::as_ref), &[name])?).await
    }

    pub fn seeder_names(&self) -> Vec<&str> {
        let mut names: Vec<_> = self.seeders.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Check if a seeder is registered
    pub fn has_seeder(&self, name: &str) -> bool {
        self.seeders.contains_key(name)
    }
}

/// Database seeder orchestrator (backward compatibility)
pub struct DatabaseSeeder {
    seeders: Vec<Arc<dyn Seeder>>,
    production_guard: bool,
    environment: Option<String>,
}

impl DatabaseSeeder {
    /// Create a new database seeder
    pub fn new() -> Self {
        Self {
            seeders: Vec::new(),
            production_guard: true,
            environment: None,
        }
    }

    /// Add a seeder
    #[allow(clippy::should_implement_trait)]
    pub fn add<S: Seeder + 'static>(mut self, seeder: S) -> Self {
        self.seeders.push(Arc::new(seeder));
        self
    }

    /// Disable production guard (use with caution!)
    pub fn without_production_guard(mut self) -> Self {
        self.production_guard = false;
        self
    }

    /// Set environment explicitly (overrides env var)
    pub fn with_environment(mut self, env: impl Into<String>) -> Self {
        self.environment = Some(env.into());
        self
    }

    /// Get current environment
    fn get_environment(&self) -> String {
        self.environment
            .clone()
            .or_else(|| std::env::var("RUST_ENV").ok())
            .or_else(|| std::env::var("APP_ENV").ok())
            .unwrap_or_else(|| "development".to_string())
    }

    /// Check if running in production
    fn is_production(&self) -> bool {
        let env = self.get_environment();
        env.to_lowercase() == "production" || env.to_lowercase() == "prod"
    }

    /// Prompt for production confirmation
    fn confirm_production(&self) -> Result<bool, SeederError> {
        use std::io::{self, Write};

        println!("\n⚠️  WARNING: You are about to seed the PRODUCTION database!");
        println!("Environment: {}", self.get_environment());
        println!("This will modify production data.");
        print!("\nType 'yes' to continue or anything else to cancel: ");
        io::stdout()
            .flush()
            .map_err(|e| SeederError::GenericError(e.to_string()))?;

        let mut input = String::new();
        io::stdin()
            .read_line(&mut input)
            .map_err(|e| SeederError::GenericError(e.to_string()))?;

        Ok(input.trim().to_lowercase() == "yes")
    }

    /// Validate dependencies and stop on the first error so that dependent
    /// seeders cannot run after a failed prerequisite.
    async fn run_selected(&self, names: &[&str]) -> Result<(), SeederError> {
        let order = plan(self.seeders.iter().map(AsRef::as_ref), names)?;
        if self.production_guard && self.is_production() && !self.confirm_production()? {
            return Err(SeederError::SeederFailed("Seeding cancelled".into()));
        }
        execute(order).await
    }

    pub async fn run_all(&self) -> Result<(), SeederError> {
        self.run_selected(&self.seeder_names()).await
    }

    pub async fn run_one(&self, index: usize) -> Result<(), SeederError> {
        let seeder = self
            .seeders
            .get(index)
            .ok_or_else(|| SeederError::SeederNotFound(format!("Seeder at index {index}")))?;
        self.run_by_name(seeder.name()).await
    }

    pub async fn run_by_name(&self, name: &str) -> Result<(), SeederError> {
        self.run_selected(&[name]).await
    }

    /// Get list of all seeder names
    pub fn seeder_names(&self) -> Vec<&str> {
        self.seeders.iter().map(|s| s.name()).collect()
    }
}

impl Default for DatabaseSeeder {
    fn default() -> Self {
        Self::new()
    }
}

/// Helper macro for creating seeders
#[macro_export]
macro_rules! seeder {
    ($name:ident, $body:expr) => {
        pub struct $name;

        #[async_trait::async_trait]
        impl $crate::seeder::Seeder for $name {
            fn name(&self) -> &str {
                stringify!($name)
            }

            async fn run(&self) -> Result<(), $crate::seeder::SeederError> {
                $body().await
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestSeeder {
        executed: Arc<std::sync::Mutex<bool>>,
    }

    #[async_trait]
    impl Seeder for TestSeeder {
        fn name(&self) -> &str {
            "TestSeeder"
        }

        async fn run(&self) -> Result<(), SeederError> {
            let mut executed = self.executed.lock().unwrap();
            *executed = true;
            Ok(())
        }
    }

    struct RecordingSeeder {
        name: &'static str,
        deps: &'static [&'static str],
        log: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    #[async_trait]
    impl Seeder for RecordingSeeder {
        fn name(&self) -> &str {
            self.name
        }
        fn dependencies(&self) -> Vec<&str> {
            self.deps.to_vec()
        }
        async fn run(&self) -> Result<(), SeederError> {
            self.log.lock().unwrap().push(self.name);
            if self.name == "fail" {
                return Err(SeederError::SeederFailed("intentional".into()));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn shared_dependencies_run_only_once_and_in_order_per_call() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let entry = |name, deps| RecordingSeeder {
            name,
            deps,
            log: log.clone(),
        };
        let runner = SeederRunner::new().add_seeders(vec![
            Box::new(entry("all", &["posts", "teams"])),
            Box::new(entry("posts", &["users"])),
            Box::new(entry("teams", &["users"])),
            Box::new(entry("users", &[])),
        ]);
        runner.run_all().await.unwrap();
        runner.run_one("posts").await.unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            ["users", "posts", "teams", "all", "users", "posts"]
        );
    }

    #[tokio::test]
    async fn invalid_graph_is_rejected_before_executing_any_seeders() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let entry = |name, deps| RecordingSeeder {
            name,
            deps,
            log: log.clone(),
        };
        let runner = SeederRunner::new().add_seeders(vec![
            Box::new(entry("a", &[])),
            Box::new(entry("b", &["c"])),
            Box::new(entry("c", &["b"])),
        ]);
        assert!(matches!(
            runner.run_all().await,
            Err(SeederError::DependencyError(_))
        ));
        let database = DatabaseSeeder::new()
            .with_environment("testing")
            .add(entry("a", &[]))
            .add(entry("b", &["missing"]));
        assert!(matches!(
            database.run_all().await,
            Err(SeederError::SeederNotFound(_))
        ));
        assert!(log.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn selecting_a_seeder_stops_on_a_failed_prerequisite() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let entry = |name, deps| RecordingSeeder {
            name,
            deps,
            log: log.clone(),
        };
        let database = DatabaseSeeder::new()
            .with_environment("testing")
            .add(entry("posts", &["fail"]))
            .add(entry("fail", &[]));
        assert!(database.run_one(0).await.is_err());
        assert_eq!(*log.lock().unwrap(), ["fail"]);
    }

    #[tokio::test]
    async fn test_database_seeder() {
        let executed = Arc::new(std::sync::Mutex::new(false));
        let seeder = TestSeeder {
            executed: executed.clone(),
        };

        let db_seeder = DatabaseSeeder::new().add(seeder);
        db_seeder.run_all().await.unwrap();

        assert!(*executed.lock().unwrap());
    }

    #[tokio::test]
    async fn test_database_seeder_run_one() {
        let executed = Arc::new(std::sync::Mutex::new(false));
        let seeder = TestSeeder {
            executed: executed.clone(),
        };

        let db_seeder = DatabaseSeeder::new().add(seeder);
        db_seeder.run_one(0).await.unwrap();

        assert!(*executed.lock().unwrap());
    }

    #[tokio::test]
    async fn test_database_seeder_run_one_invalid() {
        let db_seeder = DatabaseSeeder::new();
        // Should return an error for invalid index
        assert!(db_seeder.run_one(99).await.is_err());
    }

    #[tokio::test]
    async fn test_seeder_runner() {
        let executed = Arc::new(std::sync::Mutex::new(false));
        let seeder = TestSeeder {
            executed: executed.clone(),
        };

        let runner = SeederRunner::new().add_seeder(Box::new(seeder));

        runner.run_all().await.unwrap();

        assert!(*executed.lock().unwrap());
    }

    #[tokio::test]
    async fn test_seeder_runner_has_seeder() {
        let executed = Arc::new(std::sync::Mutex::new(false));
        let seeder = TestSeeder {
            executed: executed.clone(),
        };

        let runner = SeederRunner::new().add_seeder(Box::new(seeder));

        assert!(runner.has_seeder("TestSeeder"));
        assert!(!runner.has_seeder("NonExistent"));
    }
}
