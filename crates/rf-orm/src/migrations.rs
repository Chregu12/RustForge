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
//! - Refresh tracked migrations with their down operations and re-run
//! - Migration status reporting
//!
//! PostgreSQL and SQLite serialize migration operations on the same schema.
//! Each callback and its history write use a savepoint. A reported failure
//! stops the batch, leaving earlier successful entries available for rollback
//! or a later retry. Use the supplied context for schema operations so changes
//! stay on the same database transaction. MySQL can implicitly commit DDL and
//! therefore cannot offer the same rollback guarantees. Run only one MySQL
//! migrator per database at a time. A callback failure can leave completed DDL
//! without a history entry (or leave an entry after a partially completed down
//! callback). Inspect and reconcile the schema before retrying.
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
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, ExecResult,
    IsolationLevel, QueryResult, SqliteTransactionMode, Statement, TransactionOptions,
    TransactionTrait,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;
use thiserror::Error;
use time::{OffsetDateTime, PrimitiveDateTime};

use crate::schema_builder::{Blueprint, Schema};

mod wipe;
pub use wipe::{WipeOptions, WipeTarget};

enum MigrationConnection {
    Pool(Arc<DatabaseConnection>),
    Transaction(DatabaseTransaction),
}

// The context owns a savepoint during a migration and can also be constructed
// with a plain pool by users of the existing SchemaContext constructor.
#[async_trait]
impl ConnectionTrait for MigrationConnection {
    fn get_database_backend(&self) -> DbBackend {
        match self {
            Self::Pool(db) => db.get_database_backend(),
            Self::Transaction(tx) => tx.get_database_backend(),
        }
    }

    async fn execute_raw(&self, statement: Statement) -> Result<ExecResult, DbErr> {
        match self {
            Self::Pool(db) => db.execute_raw(statement).await,
            Self::Transaction(tx) => tx.execute_raw(statement).await,
        }
    }

    async fn execute_unprepared(&self, sql: &str) -> Result<ExecResult, DbErr> {
        match self {
            Self::Pool(db) => db.execute_unprepared(sql).await,
            Self::Transaction(tx) => tx.execute_unprepared(sql).await,
        }
    }

    async fn query_one_raw(&self, statement: Statement) -> Result<Option<QueryResult>, DbErr> {
        match self {
            Self::Pool(db) => db.query_one_raw(statement).await,
            Self::Transaction(tx) => tx.query_one_raw(statement).await,
        }
    }

    async fn query_all_raw(&self, statement: Statement) -> Result<Vec<QueryResult>, DbErr> {
        match self {
            Self::Pool(db) => db.query_all_raw(statement).await,
            Self::Transaction(tx) => tx.query_all_raw(statement).await,
        }
    }
}

impl MigrationConnection {
    async fn migration(&self) -> MigrationResult<SchemaContext> {
        let connection = match self {
            Self::Pool(db) => Self::Pool(Arc::clone(db)),
            Self::Transaction(tx) => Self::Transaction(tx.begin().await?),
        };
        Ok(SchemaContext { connection })
    }

    async fn finish<T>(self, result: MigrationResult<T>) -> MigrationResult<T> {
        if let Self::Transaction(tx) = self {
            if result.is_ok() {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
        }
        result
    }
}

/// Schema context for migrations
///
/// Provides access to schema operations within migrations
pub struct SchemaContext {
    connection: MigrationConnection,
}

impl SchemaContext {
    /// Create a new schema context
    ///
    /// Sets up schema with the given database connection
    pub async fn new(db: Arc<DatabaseConnection>) -> Self {
        Schema::set_connection(Arc::clone(&db)).await;
        Self {
            connection: MigrationConnection::Pool(db),
        }
    }

    /// Access the active database connection for data changes in a migration.
    ///
    /// On PostgreSQL and SQLite this uses the same savepoint as the schema
    /// operations and migration history. Finish transactions through the
    /// migrator so data and migration history commit together.
    pub fn connection(&self) -> &impl ConnectionTrait {
        &self.connection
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
        F: FnOnce(&mut Blueprint),
    {
        Schema::create_on(&self.connection, table_name, callback).await
    }

    /// Modify an existing table
    pub async fn table<F>(&self, table_name: &str, callback: F) -> Result<(), crate::DbError>
    where
        F: FnOnce(&mut Blueprint),
    {
        Schema::table_on(&self.connection, table_name, callback).await
    }

    /// Drop a table
    pub async fn drop(&self, table_name: &str) -> Result<(), crate::DbError> {
        Schema::drop_on(&self.connection, table_name, false).await
    }

    /// Drop a table if it exists
    pub async fn drop_if_exists(&self, table_name: &str) -> Result<(), crate::DbError> {
        Schema::drop_on(&self.connection, table_name, true).await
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
                    Schema::drop_column_on(schema.connection(), self.table, column)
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

    /// Execution timestamp (if executed), serialized as an RFC 3339 string.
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
                    .map(|dt| dt
                        .format(time::macros::format_description!(
                            "[year]-[month]-[day] [hour]:[minute]:[second]"
                        ))
                        .unwrap_or_else(|_| "unknown".to_string()))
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
    migration: String,
    batch: usize,
    executed_at: Option<OffsetDateTime>,
}

/// Migration manager
///
/// Manages the execution, tracking, and rollback of database migrations.
pub struct Migrator {
    db: Arc<DatabaseConnection>,
    migrations: Vec<Box<dyn Migration>>,
}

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

    async fn with_history<T>(
        &self,
        operation: impl AsyncFnOnce(&MigrationConnection) -> MigrationResult<T>,
    ) -> MigrationResult<T> {
        self.with_migration_connection(async |db| {
            Self::ensure_migrations_table(db).await?;
            operation(db).await
        })
        .await
    }

    async fn with_migration_connection<T>(
        &self,
        operation: impl AsyncFnOnce(&MigrationConnection) -> MigrationResult<T>,
    ) -> MigrationResult<T> {
        let mut names = HashSet::new();
        for migration in &self.migrations {
            if !names.insert(migration.name()) {
                return Err(MigrationError::InvalidState(format!(
                    "Duplicate migration name '{}'",
                    migration.name()
                )));
            }
        }

        let connection = match self.db.get_database_backend() {
            DbBackend::Postgres => {
                let tx = self
                    .db
                    .begin_with_config(Some(IsolationLevel::ReadCommitted), None)
                    .await?;
                // Lock before creating or reading a potentially brand-new ledger.
                tx.execute_unprepared(
                    "SELECT pg_advisory_xact_lock(1945471091, hashtext(current_schema()))",
                )
                .await?;
                MigrationConnection::Transaction(tx)
            }
            DbBackend::Sqlite => MigrationConnection::Transaction(
                self.db
                    .begin_with_options(TransactionOptions {
                        sqlite_transaction_mode: Some(SqliteTransactionMode::Immediate),
                        ..Default::default()
                    })
                    .await?,
            ),
            // MySQL DDL can implicitly commit a transaction and destroy savepoints.
            DbBackend::MySql => MigrationConnection::Pool(Arc::clone(&self.db)),
            _ => {
                return Err(MigrationError::InvalidState(
                    "Unsupported database backend".into(),
                ));
            }
        };

        let result = operation(&connection).await;
        connection.finish(result).await
    }

    async fn ensure_migrations_table(db: &impl ConnectionTrait) -> MigrationResult<()> {
        let backend = db.get_database_backend();
        let (id, migration, timestamp) = match backend {
            DbBackend::Postgres => ("SERIAL PRIMARY KEY", "VARCHAR(255)", "TIMESTAMP"),
            DbBackend::MySql => (
                "INTEGER PRIMARY KEY AUTO_INCREMENT",
                "VARCHAR(255)",
                "TIMESTAMP",
            ),
            DbBackend::Sqlite => ("INTEGER PRIMARY KEY AUTOINCREMENT", "TEXT", "TEXT"),
            _ => {
                return Err(MigrationError::InvalidState(
                    "Unsupported database backend".into(),
                ));
            }
        };
        db.execute_unprepared(&format!(
            "CREATE TABLE IF NOT EXISTS migrations (
                id {id},
                migration {migration} NOT NULL UNIQUE,
                batch INTEGER NOT NULL,
                executed_at {timestamp} DEFAULT CURRENT_TIMESTAMP
            )"
        ))
        .await?;
        Ok(())
    }

    async fn history(db: &impl ConnectionTrait) -> MigrationResult<Vec<MigrationRecord>> {
        let backend = db.get_database_backend();
        let sql = if backend == DbBackend::MySql {
            // The driver exposes TIMESTAMP in the session time zone. MySQL
            // reads its stored instant directly through UNIX_TIMESTAMP.
            "SELECT migration, batch, CAST(UNIX_TIMESTAMP(executed_at) AS SIGNED) AS executed_at
             FROM migrations ORDER BY batch, id"
        } else {
            "SELECT migration, batch, executed_at FROM migrations ORDER BY batch, id"
        };
        let rows = db
            .query_all_raw(Statement::from_string(backend, sql))
            .await?;
        rows.into_iter()
            .map(|row| {
                let migration = row.try_get("", "migration")?;
                let stored_batch = match backend {
                    DbBackend::Sqlite => row.try_get::<i64>("", "batch")?,
                    _ => i64::from(row.try_get::<i32>("", "batch")?),
                };
                let batch = i32::try_from(stored_batch)
                    .ok()
                    .filter(|&value| value > 0)
                    .ok_or_else(|| {
                        MigrationError::InvalidState(format!(
                            "Migration '{migration}' has an invalid batch ({stored_batch})"
                        ))
                    })?;
                let executed_at = if backend == DbBackend::MySql {
                    row.try_get::<Option<i64>>("", "executed_at")?
                        .map(|seconds| {
                            OffsetDateTime::from_unix_timestamp(seconds).map_err(|_| {
                                MigrationError::InvalidState(format!(
                                    "Migration '{migration}' has an invalid execution time"
                                ))
                            })
                        })
                        .transpose()?
                } else {
                    row.try_get::<Option<PrimitiveDateTime>>("", "executed_at")?
                        .map(PrimitiveDateTime::assume_utc)
                };
                Ok(MigrationRecord {
                    migration,
                    batch: batch as usize,
                    executed_at,
                })
            })
            .collect()
    }

    async fn record_migration(
        db: &impl ConnectionTrait,
        name: &str,
        batch: i32,
    ) -> MigrationResult<()> {
        let backend = db.get_database_backend();
        let mut values = vec![name.into(), batch.into()];
        let sql = match backend {
            DbBackend::MySql => {
                // Let the server encode the instant for its session time zone.
                "INSERT INTO migrations (migration, batch, executed_at) VALUES (?, ?, CURRENT_TIMESTAMP)"
            }
            DbBackend::Postgres => {
                "INSERT INTO migrations (migration, batch, executed_at) VALUES ($1, $2, $3)"
            }
            _ => "INSERT INTO migrations (migration, batch, executed_at) VALUES (?, ?, ?)",
        };
        if backend != DbBackend::MySql {
            let now = OffsetDateTime::now_utc();
            values.push(PrimitiveDateTime::new(now.date(), now.time()).into());
        }
        let inserted = db
            .execute_raw(Statement::from_sql_and_values(backend, sql, values))
            .await?;
        if inserted.rows_affected() != 1 {
            return Err(MigrationError::InvalidState(format!(
                "Could not record migration '{name}' in history"
            )));
        }
        Ok(())
    }

    async fn remove_migration(db: &impl ConnectionTrait, name: &str) -> MigrationResult<()> {
        let backend = db.get_database_backend();
        let sql = if backend == DbBackend::Postgres {
            "DELETE FROM migrations WHERE migration = $1"
        } else {
            "DELETE FROM migrations WHERE migration = ?"
        };
        let deleted = db
            .execute_raw(Statement::from_sql_and_values(backend, sql, [name.into()]))
            .await?;
        if deleted.rows_affected() != 1 {
            return Err(MigrationError::InvalidState(format!(
                "Could not remove migration '{name}' from history"
            )));
        }
        Ok(())
    }

    /// Run all pending migrations in registration order in a single batch.
    ///
    /// Returns the completed entries and stops on the first callback or history
    /// error. On PostgreSQL and SQLite the failing entry leaves no schema or
    /// history changes.
    pub async fn run(&self) -> MigrationResult<BatchResult> {
        self.with_history(async |db| {
            let executed = Self::history(db).await?;
            self.run_pending(db, &executed).await
        })
        .await
    }

    /// Apply pending migrations and surface the first failed step as an error.
    /// Use [Self::run] to inspect all completed entries in the batch.
    pub async fn run_checked(&self) -> MigrationResult<BatchResult> {
        let report = self.run().await?;
        if let Some((migration, error)) = report.failed.first() {
            return Err(MigrationError::ExecutionFailed {
                migration: migration.clone(),
                error: error.clone(),
            });
        }
        Ok(report)
    }

    async fn run_pending(
        &self,
        db: &MigrationConnection,
        executed: &[MigrationRecord],
    ) -> MigrationResult<BatchResult> {
        let batch = executed.last().map_or(1, |record| record.batch + 1);
        let mut result = BatchResult::new(batch);
        let executed_names: HashSet<_> = executed
            .iter()
            .map(|record| record.migration.as_str())
            .collect();

        for migration in &self.migrations {
            let name = migration.name();
            if executed_names.contains(name) {
                continue;
            }

            let batch_id = i32::try_from(batch).map_err(|_| {
                MigrationError::InvalidState("Migration batch exceeds INTEGER".into())
            })?;
            let schema = db.migration().await?;
            let change = async {
                migration.up(&schema).await?;
                Self::record_migration(&schema.connection, name, batch_id).await
            }
            .await;
            if !Self::complete_migration(schema, change, &mut result, name).await? {
                break;
            }
        }
        Ok(result)
    }

    /// Roll back the latest N existing batches, in reverse application order.
    ///
    /// None selects the latest batch, and zero selects no batches. The count
    /// refers to batches, even when history has gaps after an explicit rollback.
    pub async fn rollback(&self, steps: Option<usize>) -> MigrationResult<BatchResult> {
        self.with_history(async |db| {
            let executed = Self::history(db).await?;
            let Some(last) = executed.last() else {
                return Err(MigrationError::NoMigrationsToRollback);
            };
            let batches: BTreeSet<_> = executed.iter().map(|record| record.batch).collect();
            let selected: HashSet<_> = batches.into_iter().rev().take(steps.unwrap_or(1)).collect();
            self.rollback_records(
                db,
                last.batch,
                executed
                    .iter()
                    .filter(|record| selected.contains(&record.batch)),
            )
            .await
        })
        .await
    }

    /// Roll back exactly the specified batch.
    ///
    /// Later batches remain applied. If they depend on the selected batch, the
    /// database can reject the down operation and leave its history intact.
    pub async fn rollback_batch(&self, batch: usize) -> MigrationResult<BatchResult> {
        self.with_history(async |db| {
            let executed = Self::history(db).await?;
            let selected = executed.iter().filter(|record| record.batch == batch);
            if selected.clone().next().is_none() {
                return Err(MigrationError::InvalidState(format!(
                    "No migrations found in batch {batch}"
                )));
            }
            self.rollback_records(db, batch, selected).await
        })
        .await
    }

    async fn rollback_records<'a>(
        &self,
        db: &MigrationConnection,
        batch: usize,
        records: impl DoubleEndedIterator<Item = &'a MigrationRecord> + Send,
    ) -> MigrationResult<BatchResult> {
        // Resolve the entire requested range before changing any schema.
        let migrations = records
            .rev()
            .map(|record| {
                self.migrations
                    .iter()
                    .find(|migration| migration.name() == record.migration)
                    .ok_or_else(|| MigrationError::NotFound(record.migration.clone()))
            })
            .collect::<MigrationResult<Vec<_>>>()?;
        let mut result = BatchResult::new(batch);
        for migration in migrations {
            let name = migration.name();
            let schema = db.migration().await?;
            let change = async {
                migration.down(&schema).await?;
                Self::remove_migration(&schema.connection, name).await
            }
            .await;
            if !Self::complete_migration(schema, change, &mut result, name).await? {
                break;
            }
        }
        Ok(result)
    }

    async fn complete_migration(
        schema: SchemaContext,
        change: MigrationResult<()>,
        result: &mut BatchResult,
        name: &str,
    ) -> MigrationResult<bool> {
        // A callback or ledger error goes into the batch report. A savepoint
        // commit/rollback error instead aborts the enclosing database operation.
        if let MigrationConnection::Transaction(tx) = schema.connection {
            if change.is_ok() {
                tx.commit().await?;
            } else {
                tx.rollback().await?;
            }
        }
        match change {
            Ok(()) => {
                result.add_success(name.to_owned());
                tracing::info!(migration = name, "Migration completed");
                Ok(true)
            }
            Err(error) => {
                tracing::error!(migration = name, %error, "Migration failed");
                result.add_failure(name.to_owned(), error.to_string());
                Ok(false)
            }
        }
    }

    /// Roll back all tracked migrations and run them again (a refresh).
    ///
    /// This existing API invokes each down operation and retains any tables
    /// outside the migration history. PostgreSQL and SQLite undo the entire
    /// refresh if any operation fails.
    pub async fn fresh(&self) -> MigrationResult<BatchResult> {
        self.with_history(async |db| {
            let executed = Self::history(db).await?;
            let rollback = self.rollback_records(db, 0, executed.iter()).await?;
            if let Some((migration, error)) = rollback.failed.into_iter().next() {
                return Err(MigrationError::ExecutionFailed { migration, error });
            }

            let mut reapply = self.run_pending(db, &[]).await?;
            if let Some((migration, error)) = reapply.failed.pop() {
                return Err(MigrationError::ExecutionFailed { migration, error });
            }
            Ok(reapply)
        })
        .await
    }

    /// Get the migration history for each registered migration.
    pub async fn status(&self) -> MigrationResult<Vec<MigrationStatus>> {
        self.with_history(async |db| {
            let executed = Self::history(db).await?;
            Ok(self
                .migrations
                .iter()
                .map(|migration| {
                    let name = migration.name().to_owned();
                    let record = executed.iter().find(|record| record.migration == name);
                    MigrationStatus {
                        name,
                        executed: record.is_some(),
                        batch: record.map(|record| record.batch),
                        executed_at: record.and_then(|record| record.executed_at),
                    }
                })
                .collect())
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
        assert!(migrator.status().await.unwrap().is_empty());

        // Should be idempotent
        assert!(migrator.status().await.unwrap().is_empty());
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
