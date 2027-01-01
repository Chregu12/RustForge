//! # Migration System with Tracking
//!
//! Laravel-inspired database migration system with full tracking capabilities.
//! Supports up/down migrations, batch rollback, and migration status tracking.
//!
//! ## Features
//!
//! - Migration trait for defining up/down operations
//! - Automatic migration tracking in database
//! - Batch-based rollback support
//! - Fresh migrations (drop all and re-run)
//! - Migration status reporting
//!
//! ## Example
//!
//! ```rust,no_run
//! use rf_orm::migrations::*;
//! use rf_orm::schema_builder::Blueprint;
//! use async_trait::async_trait;
//! use sea_orm::DatabaseConnection;
//!
//! pub struct CreatePostsTable;
//!
//! #[async_trait]
//! impl Migration for CreatePostsTable {
//!     fn name(&self) -> &str {
//!         "2024_01_01_000001_create_posts_table"
//!     }
//!
//!     async fn up(&self, schema: &SchemaContext) -> Result<(), MigrationError> {
//!         schema.create("posts", |table: &mut Blueprint| {
//!             table.id();
//!             table.string("title");
//!             table.text("body");
//!             table.timestamps();
//!         }).await.map_err(|e| MigrationError::SchemaError(e.to_string()))?;
//!         Ok(())
//!     }
//!
//!     async fn down(&self, schema: &SchemaContext) -> Result<(), MigrationError> {
//!         schema.drop("posts").await.map_err(|e| MigrationError::SchemaError(e.to_string()))?;
//!         Ok(())
//!     }
//! }
//!
//! # async fn example(db: DatabaseConnection) -> Result<(), MigrationError> {
//! // Usage
//! let mut migrator = Migrator::new(db);
//! migrator.add_migration(Box::new(CreatePostsTable));
//!
//! // Run migrations
//! let result = migrator.run().await?;
//! println!("Ran {} migrations in batch {}", result.migrations_run, result.batch);
//!
//! // Rollback
//! migrator.rollback(None).await?; // Last batch
//! # Ok(())
//! # }
//! ```

use async_trait::async_trait;
use time::OffsetDateTime;
use futures::future::BoxFuture;
use sea_orm::{
    AccessMode, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr,
    IsolationLevel, Statement, TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use thiserror::Error;

use crate::schema_builder::{Schema, SchemaConnection};

/// Schema context for migrations
///
/// Provides access to schema operations within migrations
pub struct SchemaContext {
    schema: Schema,
}

impl SchemaContext {
    fn for_transaction(transaction: Arc<DatabaseTransaction>) -> Self {
        Self {
            schema: Schema::for_transaction(transaction),
        }
    }

    /// Create a new schema context
    ///
    /// Sets up schema with the given database connection
    pub async fn new(db: Arc<DatabaseConnection>) -> Self {
        // Set global connection for any static usage
        Schema::set_connection(Arc::clone(&db)).await;
        // Create instance for direct usage
        Self {
            schema: Schema::new(db),
        }
    }

    /// Create a table
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// # use rf_orm::migrations::*;
    /// # use rf_orm::schema_builder::Blueprint;
    /// # async fn example(schema: &SchemaContext) -> Result<(), Box<dyn std::error::Error>> {
    /// schema.create("posts", |table: &mut Blueprint| {
    ///     table.id();
    ///     table.string("title");
    /// }).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn create<F>(&self, table_name: &str, callback: F) -> Result<(), crate::DbError>
    where
        F: FnOnce(&mut crate::schema_builder::Blueprint),
    {
        self.schema.create(table_name, callback).await
    }

    /// Modify an existing table
    pub async fn table<F>(&self, table_name: &str, callback: F) -> Result<(), crate::DbError>
    where
        F: FnOnce(&mut crate::schema_builder::Blueprint),
    {
        self.schema.table(table_name, callback).await
    }

    /// Drop a table
    pub async fn drop(&self, table_name: &str) -> Result<(), crate::DbError> {
        self.schema.drop(table_name).await
    }

    /// Drop a table if it exists
    pub async fn drop_if_exists(&self, table_name: &str) -> Result<(), crate::DbError> {
        self.schema.drop_if_exists(table_name).await
    }
}

/// Migration error types
#[derive(Debug, Error)]
pub enum MigrationError {
    /// Database error during migration
    #[error("Database error: {0}")]
    DatabaseError(#[from] DbErr),

    /// Migration already applied
    #[error("Migration '{0}' has already been applied")]
    AlreadyApplied(String),

    /// Migration not found
    #[error("Migration '{0}' not found")]
    NotFound(String),

    /// Migration failed during execution
    #[error("Migration '{migration}' failed: {error}")]
    ExecutionFailed { migration: String, error: String },

    /// No migrations to rollback
    #[error("No migrations to rollback")]
    NoMigrationsToRollback,

    /// Invalid migration state
    #[error("Invalid migration state: {0}")]
    InvalidState(String),

    /// Schema error
    #[error("Schema error: {0}")]
    SchemaError(String),
}

/// Result type for migration operations
pub type MigrationResult<T> = Result<T, MigrationError>;

/// Migration trait that all migrations must implement
///
/// Defines the interface for database migrations with up and down operations.
#[async_trait]
pub trait Migration: Send + Sync {
    /// Returns the unique name of the migration
    ///
    /// Convention: `YYYY_MM_DD_HHMMSS_description`
    /// Example: `2024_01_01_000001_create_posts_table`
    fn name(&self) -> &str;

    /// Execute the migration (forward operation)
    ///
    /// # Arguments
    ///
    /// * `schema` - Schema context for creating/modifying tables
    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()>;

    /// Rollback the migration (reverse operation)
    ///
    /// # Arguments
    ///
    /// * `schema` - Schema context for dropping/modifying tables
    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()>;
}

/// Build a migration that creates one table on `up` and drops it on `down`.
/// The stable ledger name is `create_<table>`. Register it once with the migrator.
pub fn create_table_migration(
    table: &'static str,
    define: fn(&mut crate::Blueprint),
) -> Box<dyn Migration> {
    Box::new(TableMigration {
        name: format!("create_{table}"),
        table,
        define,
        change: TableChange::Create,
    })
}

/// Implementation of the named `add_columns` form of `migration!`.
/// The macro derives the rollback column names from the same definitions.
#[doc(hidden)]
pub fn add_columns_migration(
    name: &'static str,
    table: &'static str,
    columns: &'static [&'static str],
    define: fn(&mut crate::Blueprint),
) -> Box<dyn Migration> {
    Box::new(TableMigration {
        name: name.to_string(),
        table,
        define,
        change: TableChange::AddColumns(columns),
    })
}

#[derive(Clone, Copy)]
enum TableChange {
    Create,
    AddColumns(&'static [&'static str]),
}

struct TableMigration {
    change: TableChange,
    name: String,
    table: &'static str,
    define: fn(&mut crate::Blueprint),
}

#[async_trait]
impl Migration for TableMigration {
    fn name(&self) -> &str {
        &self.name
    }

    async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
        match self.change {
            TableChange::Create => schema.create(self.table, self.define).await,
            TableChange::AddColumns(_) => schema.table(self.table, self.define).await,
        }
        .map_err(|error| MigrationError::SchemaError(error.to_string()))
    }

    async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
        match self.change {
            TableChange::Create => schema
                .drop(self.table)
                .await
                .map_err(|error| MigrationError::SchemaError(error.to_string())),
            TableChange::AddColumns(columns) => {
                for column in columns.iter().rev() {
                    schema
                        .schema
                        .drop_column(self.table, column)
                        .await
                        .map_err(|error| MigrationError::SchemaError(error.to_string()))?;
                }
                Ok(())
            }
        }
    }
}

/// Result of migration operations
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchResult {
    /// Number of migrations that were run
    pub migrations_run: usize,

    /// The batch number
    pub batch: usize,

    /// List of successful migrations
    pub successful: Vec<String>,

    /// List of failed migrations with error messages
    pub failed: Vec<(String, String)>,
}

impl BatchResult {
    /// Create a new empty result
    pub fn new(batch: usize) -> Self {
        Self {
            migrations_run: 0,
            batch,
            successful: Vec::new(),
            failed: Vec::new(),
        }
    }

    /// Check if all migrations succeeded
    pub fn is_successful(&self) -> bool {
        self.failed.is_empty()
    }

    /// Add a successful migration
    pub fn add_success(&mut self, name: String) {
        self.successful.push(name);
        self.migrations_run += 1;
    }

    /// Add a failed migration
    pub fn add_failure(&mut self, name: String, error: String) {
        self.failed.push((name, error));
    }
}

impl fmt::Display for BatchResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Batch {}: {} migrations run, {} successful, {} failed",
            self.batch,
            self.migrations_run,
            self.successful.len(),
            self.failed.len()
        )
    }
}

/// Status of a single migration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MigrationStatus {
    /// Migration name
    pub name: String,

    /// Whether the migration has been executed
    pub executed: bool,

    /// Batch number (if executed)
    pub batch: Option<usize>,

    /// Execution timestamp (if executed)
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub executed_at: Option<OffsetDateTime>,
}

impl fmt::Display for MigrationStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.executed {
            write!(
                f,
                "[X] {} (batch: {}, executed: {})",
                self.name,
                self.batch.unwrap_or(0),
                self.executed_at
                    .and_then(|dt| dt.format(time::macros::format_description!(
                        "[year]-[month]-[day] [hour]:[minute]:[second]"
                    )).ok())
                    .unwrap_or_else(|| "unknown".to_string())
            )
        } else {
            write!(f, "[ ] {} (pending)", self.name)
        }
    }
}

/// Migration tracking record
#[derive(Debug, Clone)]
struct MigrationRecord {
    #[allow(dead_code)]
    pub id: i64,
    pub migration: String,
    pub batch: i64,
    pub executed_at: OffsetDateTime,
}

/// Migration manager
///
/// Manages the execution, tracking, and rollback of database migrations.
pub struct Migrator {
    db: Arc<DatabaseConnection>,
    migrations: Vec<Box<dyn Migration>>,
}

#[derive(Clone, Copy)]
enum MigrationSession<'a> {
    Pool(&'a DatabaseConnection),
    Locked(&'a DatabaseTransaction),
}

impl MigrationSession<'_> {
    fn connection(&self) -> &dyn SchemaConnection {
        match self {
            Self::Pool(db) => *db,
            Self::Locked(tx) => *tx,
        }
    }
}

#[derive(Clone, Copy)]
enum MigrationStep {
    Up(usize),
    Down,
}

#[rf_macros::script_facade]
impl Migrator {
    /// Create a new migrator instance
    ///
    /// # Arguments
    ///
    /// * `db` - Database connection
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            db: Arc::new(db),
            migrations: Vec::new(),
        }
    }

    /// Add a migration to the migrator
    ///
    /// # Arguments
    ///
    /// * `migration` - Boxed migration implementation
    pub fn add_migration(&mut self, migration: Box<dyn Migration>) {
        self.migrations.push(migration);
    }

    /// Add multiple migrations at once
    ///
    /// # Arguments
    ///
    /// * `migrations` - Vector of boxed migrations
    pub fn add_migrations(&mut self, migrations: Vec<Box<dyn Migration>>) {
        self.migrations.extend(migrations);
    }

    /// Ensure the migrations table exists
    async fn ensure_migrations_table(db: &dyn SchemaConnection) -> MigrationResult<()> {
        let backend = db.backend();

        let create_table_sql = match backend {
            DbBackend::Postgres => {
                r#"
                CREATE TABLE IF NOT EXISTS migrations (
                    id SERIAL PRIMARY KEY,
                    migration VARCHAR(255) NOT NULL UNIQUE,
                    batch INTEGER NOT NULL,
                    executed_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                )
                "#
            }
            DbBackend::MySql => {
                r#"
                CREATE TABLE IF NOT EXISTS migrations (
                    id INTEGER PRIMARY KEY AUTO_INCREMENT,
                    migration VARCHAR(255) NOT NULL UNIQUE,
                    batch INTEGER NOT NULL,
                    executed_at TIMESTAMP DEFAULT CURRENT_TIMESTAMP
                )
                "#
            }
            DbBackend::Sqlite => {
                r#"
                CREATE TABLE IF NOT EXISTS migrations (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    migration TEXT NOT NULL UNIQUE,
                    batch INTEGER NOT NULL,
                    executed_at TEXT DEFAULT CURRENT_TIMESTAMP
                )
                "#
            }
            _ => return Err(MigrationError::InvalidState("Unsupported migration database backend".into())),
        };

        db.execute_statement(Statement::from_string(backend, create_table_sql))
            .await?;

        Ok(())
    }

    /// Get all executed migrations from the database
    async fn get_executed_migrations(
        db: &dyn SchemaConnection,
    ) -> MigrationResult<Vec<MigrationRecord>> {
        let backend = db.backend();
        let query = Statement::from_string(
            backend,
            "SELECT id, migration, batch, executed_at FROM migrations ORDER BY id",
        );

        let results = db.query_all_statement(query).await?;

        let mut records = Vec::new();
        for row in results {
            // PostgreSQL SERIAL and INTEGER return int4, SQLite uses int8.
            let number = |column| {
                row.try_get::<i64>("", column)
                    .or_else(|_| row.try_get::<i32>("", column).map(i64::from))
            };
            let id = number("id")?;
            let migration: String = row.try_get("", "migration")?;
            let batch = number("batch")?;

            // Handle different timestamp formats across databases
            let executed_at = if let Ok(dt) = row.try_get::<OffsetDateTime>("", "executed_at") {
                dt
            } else if let Ok(dt) = row.try_get::<time::PrimitiveDateTime>("", "executed_at") {
                dt.assume_utc()
            } else {
                let text = row.try_get::<String>("", "executed_at")?;
                OffsetDateTime::parse(&text, &time::format_description::well_known::Rfc3339)
                    .or_else(|_| time::PrimitiveDateTime::parse(&text,
                        time::macros::format_description!("[year]-[month]-[day] [hour]:[minute]:[second]"))
                        .map(time::PrimitiveDateTime::assume_utc))
                    .map_err(|_| MigrationError::InvalidState(format!(
                        "Invalid execution timestamp for migration {migration}"
                    )))?
            };

            records.push(MigrationRecord {
                id,
                migration,
                batch,
                executed_at,
            });
        }

        Ok(records)
    }

    /// Get the next batch number
    async fn get_next_batch(db: &dyn SchemaConnection) -> MigrationResult<usize> {
        let backend = db.backend();
        let query =
            Statement::from_string(backend, "SELECT MAX(batch) as max_batch FROM migrations");

        let result = db.query_one_statement(query).await?;

        if let Some(row) = result {
            let max_batch = row.try_get::<Option<i64>>("", "max_batch").or_else(|_| {
                row.try_get::<Option<i32>>("", "max_batch")
                    .map(|n| n.map(i64::from))
            })?;
            Ok(max_batch.map(|b| b as usize + 1).unwrap_or(1))
        } else {
            Ok(1)
        }
    }

    /// Record a migration execution
    async fn record_migration(
        db: &dyn SchemaConnection,
        name: &str,
        batch: usize,
    ) -> MigrationResult<()> {
        let backend = db.backend();

        let batch = i32::try_from(batch)
            .map_err(|_| MigrationError::InvalidState("Migration batch overflow".into()))?;
        let sql = match backend {
            DbBackend::Postgres => "INSERT INTO migrations (migration, batch) VALUES ($1, $2)",
            _ => "INSERT INTO migrations (migration, batch) VALUES (?, ?)",
        };
        db.execute_statement(Statement::from_sql_and_values(
            backend,
            sql,
            [name.into(), batch.into()],
        ))
        .await?;
        Ok(())
    }

    /// Remove a migration record
    async fn remove_migration(db: &dyn SchemaConnection, name: &str) -> MigrationResult<()> {
        let backend = db.backend();
        let sql = match backend {
            DbBackend::Postgres => "DELETE FROM migrations WHERE migration = $1",
            _ => "DELETE FROM migrations WHERE migration = ?",
        };
        let deleted = db
            .execute_statement(Statement::from_sql_and_values(backend, sql, [name.into()]))
            .await?;
        if deleted.rows_affected() != 1 {
            return Err(MigrationError::NotFound(name.into()));
        }
        Ok(())
    }

    async fn with_session<T>(
        &self,
        operation: impl for<'a> FnOnce(
            &'a Self,
            MigrationSession<'a>,
        ) -> BoxFuture<'a, MigrationResult<T>>,
    ) -> MigrationResult<T> {
        let mut names = HashSet::new();
        for migration in &self.migrations {
            if !names.insert(migration.name()) {
                return Err(MigrationError::InvalidState(format!(
                    "Duplicate migration name: {}",
                    migration.name()
                )));
            }
        }
        let backend = self.db.backend();
        let transaction = match backend {
            DbBackend::MySql => {
                // MySQL DDL implicitly commits, so keep the pool-based path.
                Self::ensure_migrations_table(self.db.as_ref()).await?;
                return operation(self, MigrationSession::Pool(self.db.as_ref())).await;
            }
            DbBackend::Postgres => {
                self.db
                    .begin_with_config(
                        Some(IsolationLevel::ReadCommitted),
                        Some(AccessMode::ReadWrite),
                    )
                    .await?
            }
            DbBackend::Sqlite => {
                // Create the ledger before starting the transaction. The first
                // statement inside it can then acquire the writer lock without
                // upgrading a read snapshot.
                Self::ensure_migrations_table(self.db.as_ref()).await?;
                self.db.begin().await?
            }
            _ => return Err(MigrationError::InvalidState("Unsupported migration database backend".into())),
        };

        let result = async {
            match backend {
                DbBackend::Postgres => {
                    // A database-wide key shared by every RustForge migrator.
                    transaction
                        .execute_unprepared("SELECT pg_advisory_xact_lock(7276831178947824981)")
                        .await?;
                    Self::ensure_migrations_table(&transaction).await?;
                }
                DbBackend::Sqlite => {
                    transaction
                        .execute_unprepared("UPDATE migrations SET batch = batch WHERE 0")
                        .await?;
                }
                _ => unreachable!("the migration transaction supports only PostgreSQL and SQLite"),
            }
            operation(self, MigrationSession::Locked(&transaction)).await
        }
        .await;

        match result {
            Ok(result) => {
                transaction.commit().await?;
                Ok(result)
            }
            Err(error) => {
                transaction.rollback().await?;
                Err(error)
            }
        }
    }

    async fn apply_step(
        migration: &dyn Migration,
        schema: &SchemaContext,
        db: &dyn SchemaConnection,
        step: MigrationStep,
    ) -> MigrationResult<()> {
        match step {
            MigrationStep::Up(batch) => {
                migration.up(schema).await?;
                Self::record_migration(db, migration.name(), batch).await
            }
            MigrationStep::Down => {
                migration.down(schema).await?;
                Self::remove_migration(db, migration.name()).await
            }
        }
    }

    async fn run_step(
        &self,
        session: MigrationSession<'_>,
        migration: &dyn Migration,
        step: MigrationStep,
        report: &mut BatchResult,
    ) -> MigrationResult<bool> {
        let result = match session {
            MigrationSession::Pool(db) => {
                let schema = SchemaContext::new(Arc::clone(&self.db)).await;
                Self::apply_step(migration, &schema, db, step).await
            }
            MigrationSession::Locked(tx) => {
                let savepoint = Arc::new(tx.begin().await?);
                let result = {
                    let schema = SchemaContext::for_transaction(Arc::clone(&savepoint));
                    Self::apply_step(migration, &schema, savepoint.as_ref(), step).await
                };
                let savepoint = Arc::into_inner(savepoint).ok_or_else(|| {
                    MigrationError::InvalidState("Migration transaction is still in use".into())
                })?;
                match result {
                    Ok(()) => savepoint.commit().await?,
                    Err(_) => savepoint.rollback().await?,
                }
                result
            }
        };

        let name = migration.name();
        match result {
            Ok(()) => {
                report.add_success(name.to_owned());
                tracing::info!(migration = name, "Migration step completed");
                Ok(true)
            }
            Err(error) => {
                tracing::error!(migration = name, %error, "Migration step failed");
                report.add_failure(name.to_owned(), error.to_string());
                Ok(false)
            }
        }
    }

    fn require_success(report: BatchResult) -> MigrationResult<BatchResult> {
        if let Some((migration, error)) = report.failed.first() {
            return Err(MigrationError::ExecutionFailed {
                migration: migration.clone(),
                error: error.clone(),
            });
        }
        Ok(report)
    }

    /// Apply pending migrations, returning an error on the first failed step.
    /// Use [`Self::run`] if you need the partial batch report on failure.
    pub async fn run_checked(&self) -> MigrationResult<BatchResult> {
        Self::require_success(self.run().await?)
    }

    /// Run pending migrations in one batch. SQLite and PostgreSQL commit each
    /// successful step with its ledger entry and roll back the failed step.
    pub async fn run(&self) -> MigrationResult<BatchResult> {
        self.with_session(|migrator, session| Box::pin(migrator.run_pending(session)))
            .await
    }

    async fn run_pending(&self, session: MigrationSession<'_>) -> MigrationResult<BatchResult> {
        let db = session.connection();
        let mut executed: HashSet<_> = Self::get_executed_migrations(db)
            .await?
            .into_iter()
            .map(|record| record.migration)
            .collect();
        let batch = Self::get_next_batch(db).await?;
        let mut report = BatchResult::new(batch);

        for migration in &self.migrations {
            if !executed.insert(migration.name().to_owned()) {
                continue;
            }
            if !self
                .run_step(
                    session,
                    migration.as_ref(),
                    MigrationStep::Up(batch),
                    &mut report,
                )
                .await?
            {
                break;
            }
        }

        Ok(report)
    }

    async fn rollback_records(
        &self,
        session: MigrationSession<'_>,
        records: impl DoubleEndedIterator<Item = MigrationRecord>,
        batch: usize,
    ) -> MigrationResult<BatchResult> {
        let mut report = BatchResult::new(batch);
        for record in records.rev() {
            let migration = self
                .migrations
                .iter()
                .find(|migration| migration.name() == record.migration)
                .ok_or_else(|| MigrationError::NotFound(record.migration.clone()))?;
            if !self
                .run_step(
                    session,
                    migration.as_ref(),
                    MigrationStep::Down,
                    &mut report,
                )
                .await?
            {
                break;
            }
        }
        Ok(report)
    }

    /// Roll back the last N batches. The default rolls back only the last batch.
    pub async fn rollback(&self, steps: Option<usize>) -> MigrationResult<BatchResult> {
        self.with_session(|migrator, session| {
            Box::pin(async move {
                let executed = Self::get_executed_migrations(session.connection()).await?;
                let max_batch = executed
                    .iter()
                    .map(|record| record.batch)
                    .max()
                    .ok_or(MigrationError::NoMigrationsToRollback)?;
                let steps = i64::try_from(steps.unwrap_or(1)).unwrap_or(i64::MAX);
                let min_batch = max_batch.saturating_sub(steps).saturating_add(1).max(1);
                let records = executed
                    .into_iter()
                    .filter(|record| record.batch >= min_batch);
                migrator
                    .rollback_records(session, records, max_batch as usize)
                    .await
            })
        })
        .await
    }

    /// Roll back a specific batch.
    pub async fn rollback_batch(&self, batch: usize) -> MigrationResult<BatchResult> {
        self.with_session(|migrator, session| {
            Box::pin(async move {
                let executed = Self::get_executed_migrations(session.connection()).await?;
                let mut records = executed
                    .into_iter()
                    .filter(|record| usize::try_from(record.batch) == Ok(batch))
                    .peekable();
                if records.peek().is_none() {
                    return Err(MigrationError::InvalidState(format!(
                        "No migrations found in batch {batch}"
                    )));
                }
                migrator.rollback_records(session, records, batch).await
            })
        })
        .await
    }

    /// Roll back all migrations and apply them again. On SQLite and PostgreSQL,
    /// a failed step leaves the original schema and ledger intact.
    pub async fn fresh(&self) -> MigrationResult<BatchResult> {
        self.with_session(|migrator, session| {
            Box::pin(async move {
                let executed = Self::get_executed_migrations(session.connection()).await?;
                Self::require_success(
                    migrator
                        .rollback_records(session, executed.into_iter(), 0)
                        .await?,
                )?;
                Self::require_success(migrator.run_pending(session).await?)
            })
        })
        .await
    }

    /// Return the status of registered migrations.
    pub async fn status(&self) -> MigrationResult<Vec<MigrationStatus>> {
        self.with_session(|migrator, session| {
            Box::pin(async move {
                let executed = Self::get_executed_migrations(session.connection()).await?;
                Ok(migrator
                    .migrations
                    .iter()
                    .map(|migration| {
                        let name = migration.name().to_owned();
                        let record = executed.iter().find(|record| record.migration == name);
                        MigrationStatus {
                            name,
                            executed: record.is_some(),
                            batch: record.map(|record| record.batch as usize),
                            executed_at: record.map(|record| record.executed_at),
                        }
                    })
                    .collect())
            })
        })
        .await
    }

    /// Get database connection
    pub fn connection(&self) -> &DatabaseConnection {
        &self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::Database;

    struct TestMigration1;

    #[async_trait]
    impl Migration for TestMigration1 {
        fn name(&self) -> &str {
            "2024_01_01_000001_test_migration_1"
        }

        async fn up(&self, _schema: &SchemaContext) -> MigrationResult<()> {
            Ok(())
        }

        async fn down(&self, _schema: &SchemaContext) -> MigrationResult<()> {
            Ok(())
        }
    }

    struct TestMigration2;

    #[async_trait]
    impl Migration for TestMigration2 {
        fn name(&self) -> &str {
            "2024_01_01_000002_test_migration_2"
        }

        async fn up(&self, _schema: &SchemaContext) -> MigrationResult<()> {
            Ok(())
        }

        async fn down(&self, _schema: &SchemaContext) -> MigrationResult<()> {
            Ok(())
        }
    }

    struct CreateTestPostsTable;

    #[async_trait]
    impl Migration for CreateTestPostsTable {
        fn name(&self) -> &str {
            "2024_01_01_000003_create_test_posts_table"
        }

        async fn up(&self, schema: &SchemaContext) -> MigrationResult<()> {
            schema
                .create("test_posts", |table| {
                    table.id();
                    table.string("title");
                    table.text("body");
                    table.boolean("published").default("false");
                    table.timestamps();
                })
                .await
                .map_err(|e| MigrationError::SchemaError(e.to_string()))?;
            Ok(())
        }

        async fn down(&self, schema: &SchemaContext) -> MigrationResult<()> {
            schema
                .drop("test_posts")
                .await
                .map_err(|e| MigrationError::SchemaError(e.to_string()))?;
            Ok(())
        }
    }

    async fn setup_test_db() -> DatabaseConnection {
        Database::connect("sqlite::memory:")
            .await
            .expect("Failed to connect to test database")
    }

    #[tokio::test]
    async fn test_migrator_creation() {
        let db = setup_test_db().await;
        let migrator = Migrator::new(db);
        assert_eq!(migrator.migrations.len(), 0);
    }

    #[tokio::test]
    async fn test_add_migration() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));
        assert_eq!(migrator.migrations.len(), 1);

        migrator.add_migration(Box::new(TestMigration2));
        assert_eq!(migrator.migrations.len(), 2);
    }

    #[tokio::test]
    async fn test_add_multiple_migrations() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        let migrations: Vec<Box<dyn Migration>> =
            vec![Box::new(TestMigration1), Box::new(TestMigration2)];

        migrator.add_migrations(migrations);
        assert_eq!(migrator.migrations.len(), 2);
    }

    #[tokio::test]
    async fn test_ensure_migrations_table() {
        let db = setup_test_db().await;
        let migrator = Migrator::new(db);

        // Should not fail
        Migrator::ensure_migrations_table(migrator.connection())
            .await
            .unwrap();

        // Should be idempotent
        Migrator::ensure_migrations_table(migrator.connection())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_migration_tracking() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));
        migrator.add_migration(Box::new(TestMigration2));

        // Run migrations
        let result = migrator.run().await.unwrap();
        assert_eq!(result.migrations_run, 2);
        assert_eq!(result.batch, 1);
        assert!(result.is_successful());

        // Check status
        let status = migrator.status().await.unwrap();
        assert_eq!(status.len(), 2);
        assert!(status[0].executed);
        assert!(status[1].executed);
        assert_eq!(status[0].batch, Some(1));
        assert_eq!(status[1].batch, Some(1));

        // Running again should not execute anything
        let result2 = migrator.run().await.unwrap();
        assert_eq!(result2.migrations_run, 0);
    }

    #[tokio::test]
    async fn test_rollback() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));
        migrator.add_migration(Box::new(TestMigration2));

        // Run migrations
        migrator.run().await.unwrap();

        // Rollback last batch
        let result = migrator.rollback(None).await.unwrap();
        assert_eq!(result.migrations_run, 2);

        // Check status
        let status = migrator.status().await.unwrap();
        assert!(!status[0].executed);
        assert!(!status[1].executed);
    }

    #[tokio::test]
    async fn test_rollback_steps() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));
        migrator.add_migration(Box::new(TestMigration2));

        // Run migrations - batch 1
        migrator.run().await.unwrap();

        // Add and run more migrations - batch 2
        migrator.add_migration(Box::new(CreateTestPostsTable));
        migrator.run().await.unwrap();

        // Rollback 1 step (only batch 2)
        let result = migrator.rollback(Some(1)).await.unwrap();
        assert!(result.migrations_run <= 1);

        // First 2 migrations should still be executed
        let status = migrator.status().await.unwrap();
        assert!(status[0].executed);
        assert!(status[1].executed);
    }

    #[tokio::test]
    async fn test_rollback_batch() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));

        // Run migrations
        migrator.run().await.unwrap();

        // Rollback specific batch
        let result = migrator.rollback_batch(1).await.unwrap();
        assert_eq!(result.migrations_run, 1);

        // Check status
        let status = migrator.status().await.unwrap();
        assert!(!status[0].executed);
    }

    #[tokio::test]
    async fn test_fresh_migrations() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(TestMigration1));
        migrator.add_migration(Box::new(TestMigration2));

        // Run migrations
        migrator.run().await.unwrap();

        // Fresh - should rollback and re-run
        let result = migrator.fresh().await.unwrap();
        assert_eq!(result.migrations_run, 2);
        assert_eq!(result.batch, 1);

        // All migrations should be executed
        let status = migrator.status().await.unwrap();
        assert!(status[0].executed);
        assert!(status[1].executed);
    }

    #[tokio::test]
    async fn test_migration_with_schema_operations() {
        let db = setup_test_db().await;
        let mut migrator = Migrator::new(db);

        migrator.add_migration(Box::new(CreateTestPostsTable));

        // Run migration
        let result = migrator.run().await.unwrap();
        assert_eq!(result.migrations_run, 1);
        assert!(result.is_successful());

        // Rollback
        let rollback_result = migrator.rollback(None).await.unwrap();
        assert_eq!(rollback_result.migrations_run, 1);
        assert!(rollback_result.is_successful());
    }

    #[tokio::test]
    async fn test_batch_result_display() {
        let mut result = BatchResult::new(1);
        result.add_success("migration_1".to_string());
        result.add_success("migration_2".to_string());

        let display = result.to_string();
        assert!(display.contains("Batch 1"));
        assert!(display.contains("2 migrations run"));
        assert!(display.contains("2 successful"));
        assert!(display.contains("0 failed"));
    }

    #[tokio::test]
    async fn test_batch_result_with_failures() {
        let mut result = BatchResult::new(1);
        result.add_success("migration_1".to_string());
        result.add_failure("migration_2".to_string(), "Test error".to_string());

        assert!(!result.is_successful());
        assert_eq!(result.successful.len(), 1);
        assert_eq!(result.failed.len(), 1);
    }

    #[tokio::test]
    async fn test_migration_status_display() {
        let status = MigrationStatus {
            name: "test_migration".to_string(),
            executed: true,
            batch: Some(1),
            executed_at: Some(OffsetDateTime::now_utc()),
        };

        let display = status.to_string();
        assert!(display.contains("[X]"));
        assert!(display.contains("test_migration"));
        assert!(display.contains("batch: 1"));
    }

    #[tokio::test]
    async fn test_migration_status_pending() {
        let status = MigrationStatus {
            name: "pending_migration".to_string(),
            executed: false,
            batch: None,
            executed_at: None,
        };

        let display = status.to_string();
        assert!(display.contains("[ ]"));
        assert!(display.contains("pending_migration"));
        assert!(display.contains("pending"));
    }

    #[tokio::test]
    async fn test_no_migrations_to_rollback() {
        let db = setup_test_db().await;
        let migrator = Migrator::new(db);

        // Try to rollback without any migrations
        let result = migrator.rollback(None).await;
        assert!(result.is_err());
        match result {
            Err(MigrationError::NoMigrationsToRollback) => (),
            _ => panic!("Expected NoMigrationsToRollback error"),
        }
    }

    #[tokio::test]
    async fn test_migration_error_types() {
        // Test error display
        let err = MigrationError::AlreadyApplied("test_migration".to_string());
        assert!(err.to_string().contains("already been applied"));

        let err = MigrationError::NotFound("missing_migration".to_string());
        assert!(err.to_string().contains("not found"));

        let err = MigrationError::InvalidState("bad state".to_string());
        assert!(err.to_string().contains("Invalid migration state"));
    }
}
