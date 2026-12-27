//! Database testing utilities
//!
//! Provides utilities for testing with databases including test database setup,
//! migrations, transaction management, and database assertions.

use std::collections::HashMap;
use thiserror::Error;

/// Database testing errors
#[derive(Debug, Error)]
pub enum DatabaseTestError {
    #[error("Connection error: {0}")]
    ConnectionError(String),

    #[error("Migration error: {0}")]
    MigrationError(String),

    #[error("Seeder error: {0}")]
    SeederError(String),

    #[error("Transaction error: {0}")]
    TransactionError(String),

    #[error("Setup error: {0}")]
    SetupError(String),

    #[error("Assertion failed: {0}")]
    AssertionFailed(String),

    #[error("Query error: {0}")]
    QueryError(String),
}

/// Test database configuration
#[derive(Clone, Debug)]
pub struct TestDatabaseConfig {
    /// Database URL
    pub url: String,

    /// Whether to run migrations automatically
    pub auto_migrate: bool,

    /// Whether to seed the database
    pub auto_seed: bool,

    /// Whether to use transactions (rollback after each test)
    pub use_transactions: bool,
}

impl Default for TestDatabaseConfig {
    fn default() -> Self {
        Self {
            url: "sqlite::memory:".to_string(),
            auto_migrate: true,
            auto_seed: false,
            use_transactions: true,
        }
    }
}

/// Disposable in-memory SQLite database and optional schema/seed recipes.
/// Connections obtained before a reset are closed when the new database is ready.
pub struct TestDatabase {
    config: TestDatabaseConfig,
    #[cfg(feature = "orm")]
    database: tokio::sync::RwLock<Option<sea_orm::DatabaseConnection>>,
    #[cfg(feature = "orm")]
    migrations: Vec<String>,
    #[cfg(feature = "orm")]
    seed: Vec<String>,
}

#[cfg(not(feature = "orm"))]
fn orm_required() -> DatabaseTestError {
    DatabaseTestError::SetupError("Enable the orm feature for executable database testing".into())
}

impl TestDatabase {
    pub async fn new() -> Result<Self, DatabaseTestError> {
        Self::with_config(TestDatabaseConfig::default()).await
    }

    pub async fn with_config(config: TestDatabaseConfig) -> Result<Self, DatabaseTestError> {
        Self::with_sql(config, &[], &[]).await
    }

    /// Initialize a private database from SQL statements in declaration order.
    pub async fn with_sql(
        config: TestDatabaseConfig,
        migrations: &[&str],
        seed: &[&str],
    ) -> Result<Self, DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            if config.url != "sqlite::memory:" {
                return Err(DatabaseTestError::SetupError(
                    "TestDatabase requires private sqlite::memory:".into(),
                ));
            }
            let database = Self {
                config,
                database: tokio::sync::RwLock::new(None),
                migrations: migrations.iter().map(|sql| (*sql).to_owned()).collect(),
                seed: seed.iter().map(|sql| (*sql).to_owned()).collect(),
            };
            database.refresh().await?;
            Ok(database)
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (config, migrations, seed);
            Err(orm_required())
        }
    }

    #[cfg(feature = "orm")]
    pub async fn connection(&self) -> Result<sea_orm::DatabaseConnection, DatabaseTestError> {
        self.database
            .read()
            .await
            .as_ref()
            .cloned()
            .ok_or_else(|| DatabaseTestError::SetupError("Test database is closed".into()))
    }

    /// Open a rollback-on-drop guard for a transaction-enabled fixture.
    #[cfg(feature = "orm")]
    pub async fn transaction(&self) -> Result<TransactionGuard, DatabaseTestError> {
        if !self.config.use_transactions {
            return Err(DatabaseTestError::SetupError(
                "Transactions disabled for this fixture".into(),
            ));
        }
        TransactionGuard::begin(&self.connection().await?).await
    }

    pub async fn migrate(&self) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            apply_sql(&self.connection().await?, &self.migrations).await
        }
        #[cfg(not(feature = "orm"))]
        {
            Err(orm_required())
        }
    }

    pub async fn seed(&self) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            apply_sql(&self.connection().await?, &self.seed).await
        }
        #[cfg(not(feature = "orm"))]
        {
            Err(orm_required())
        }
    }

    pub async fn refresh(&self) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            self.replace(true).await
        }
        #[cfg(not(feature = "orm"))]
        {
            Err(orm_required())
        }
    }

    pub async fn rollback_all(&self) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            self.replace(false).await
        }
        #[cfg(not(feature = "orm"))]
        {
            Err(orm_required())
        }
    }

    pub async fn cleanup(&self) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            if let Some(db) = self.database.write().await.take() {
                close_database(db).await?;
            }
            Ok(())
        }
        #[cfg(not(feature = "orm"))]
        {
            Err(orm_required())
        }
    }

    #[cfg(feature = "orm")]
    async fn replace(&self, prepare: bool) -> Result<(), DatabaseTestError> {
        let mut current = self.database.write().await;
        let next = connect_sqlite("sqlite::memory:").await?;
        if prepare && self.config.auto_migrate {
            apply_sql(&next, &self.migrations).await?;
        }
        if prepare && self.config.auto_seed {
            apply_sql(&next, &self.seed).await?;
        }
        if let Some(old) = current.replace(next) {
            close_database(old).await?;
        }
        Ok(())
    }

    pub fn connection_string(&self) -> &str {
        &self.config.url
    }

    pub fn config(&self) -> &TestDatabaseConfig {
        &self.config
    }
}

#[cfg(feature = "orm")]
async fn connect_sqlite(url: &str) -> Result<sea_orm::DatabaseConnection, DatabaseTestError> {
    let mut options = sea_orm::ConnectOptions::new(url);
    options.max_connections(1).sqlx_logging(false);
    sea_orm::Database::connect(options).await.map_err(|_| {
        DatabaseTestError::ConnectionError("Could not open SQLite test database".into())
    })
}

#[cfg(feature = "orm")]
async fn close_database(db: sea_orm::DatabaseConnection) -> Result<(), DatabaseTestError> {
    db.close()
        .await
        .map_err(|_| DatabaseTestError::ConnectionError("Could not close test database".into()))
}

#[cfg(feature = "orm")]
async fn apply_sql(
    db: &sea_orm::DatabaseConnection,
    statements: &[String],
) -> Result<(), DatabaseTestError> {
    use sea_orm::{ConnectionTrait, TransactionTrait};
    let transaction = db.begin().await.map_err(|_| {
        DatabaseTestError::TransactionError("Could not start setup transaction".into())
    })?;
    for (index, statement) in statements.iter().enumerate() {
        transaction
            .execute_unprepared(statement)
            .await
            .map_err(|_| {
                DatabaseTestError::SetupError(format!("Setup statement {} failed", index + 1))
            })?;
    }
    transaction
        .commit()
        .await
        .map_err(|_| DatabaseTestError::TransactionError("Could not commit setup".into()))
}

/// Clear application rows in an explicitly supplied SQLite fixture file.
/// This preserves its schema. Use `TestDatabase::refresh` to rebuild a private fixture.
pub async fn refresh_database(database_url: &str) -> Result<(), DatabaseTestError> {
    helpers::truncate_all_tables(database_url).await
}

/// Macro to create a test with database setup
///
/// # Example
///
/// ```ignore
/// use rf_testing::test_with_db;
///
/// test_with_db!(test_user_creation, |db| async move {
///     // Your test code here
///     // db is a TestDatabase instance
///     Ok(())
/// });
/// ```
#[macro_export]
macro_rules! test_with_db {
    ($name:ident, $body:expr) => {
        #[tokio::test]
        async fn $name() -> Result<(), Box<dyn std::error::Error>> {
            let test_db = $crate::database::TestDatabase::new().await?;

            let result = $body(&test_db).await;

            test_db.cleanup().await?;

            result
        }
    };
}

/// Macro to create a test with database and automatic cleanup
///
/// This version automatically handles errors and cleanup.
#[macro_export]
macro_rules! test_with_db_cleanup {
    ($name:ident, $body:expr) => {
        #[tokio::test]
        async fn $name() {
            let test_db = $crate::database::TestDatabase::new()
                .await
                .expect("Failed to create test database");

            $body(&test_db).await.expect("Test failed");

            test_db.cleanup().await.expect("Failed to cleanup database");
        }
    };
}

/// A real SeaORM transaction. Dropping an uncommitted guard rolls it back.
#[cfg(feature = "orm")]
pub struct TransactionGuard(sea_orm::DatabaseTransaction);

#[cfg(feature = "orm")]
impl TransactionGuard {
    pub async fn begin(db: &sea_orm::DatabaseConnection) -> Result<Self, DatabaseTestError> {
        use sea_orm::TransactionTrait;
        db.begin().await.map(Self).map_err(|_| transaction_error())
    }

    pub fn connection(&self) -> &sea_orm::DatabaseTransaction {
        &self.0
    }

    pub async fn commit(self) -> Result<(), DatabaseTestError> {
        self.0.commit().await.map_err(|_| transaction_error())
    }

    pub async fn rollback(self) -> Result<(), DatabaseTestError> {
        self.0.rollback().await.map_err(|_| transaction_error())
    }
}

#[cfg(feature = "orm")]
fn transaction_error() -> DatabaseTestError {
    DatabaseTestError::TransactionError("Database test transaction failed".into())
}

pub mod helpers {
    use super::*;

    #[cfg(feature = "orm")]
    async fn open_fixture(url: &str) -> Result<sea_orm::DatabaseConnection, DatabaseTestError> {
        if !url.strip_prefix("sqlite://").is_some_and(|path| {
            !path.is_empty()
                && !path.starts_with("//")
                && !path.contains(":memory:")
                && !path.contains(['?', '#', '%', '\\'])
                && !path.starts_with("file:")
        }) {
            return Err(DatabaseTestError::SetupError(
                "Provide an existing local SQLite fixture URL without options".into(),
            ));
        }
        connect_sqlite(&format!("{url}?mode=rw")).await
    }

    pub async fn truncate_all_tables(url: &str) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            use sea_orm::{
                sea_query::{Alias, Query},
                ConnectionTrait,
            };
            let db = open_fixture(url).await?;
            let transaction = TransactionGuard::begin(&db).await?;
            let db = transaction.connection();
            db.execute_unprepared("PRAGMA defer_foreign_keys = ON")
                .await
                .map_err(|_| transaction_error())?;
            let tables = db.query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
            )).await.map_err(|_| transaction_error())?;
            for table in tables {
                let name: String = table.try_get("", "name").map_err(|_| transaction_error())?;
                db.execute_raw(
                    db.get_database_backend()
                        .build(Query::delete().from_table(Alias::new(name))),
                )
                .await
                .map_err(|_| transaction_error())?;
            }
            transaction.commit().await
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = url;
            Err(orm_required())
        }
    }

    pub async fn truncate_table(url: &str, table: &str) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            use sea_orm::{
                sea_query::{Alias, Query},
                ConnectionTrait,
            };
            let db = open_fixture(url).await?;
            db.execute_raw(
                db.get_database_backend()
                    .build(Query::delete().from_table(Alias::new(table))),
            )
            .await
            .map_err(|_| DatabaseTestError::QueryError("Could not clear fixture table".into()))?;
            Ok(())
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (url, table);
            Err(orm_required())
        }
    }

    pub async fn get_row_count(url: &str, table: &str) -> Result<i64, DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            let count = query::count_where(&open_fixture(url).await?, table, &[]).await?;
            i64::try_from(count)
                .map_err(|_| DatabaseTestError::QueryError("Invalid row count".into()))
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (url, table);
            Err(orm_required())
        }
    }

    pub async fn table_exists(url: &str, table: &str) -> Result<bool, DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
            let db = open_fixture(url).await?;
            let row = db
                .query_one_raw(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?",
                    [table.into()],
                ))
                .await
                .map_err(|_| {
                    DatabaseTestError::QueryError("Could not inspect fixture schema".into())
                })?;
            Ok(row.is_some())
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (url, table);
            Err(orm_required())
        }
    }
}

// ============================================================================
// Database Assertions - Laravel-style testing utilities
// ============================================================================

/// Database assertion utilities
///
/// Provides Laravel-style database assertions for elegant testing.
pub mod assertions {
    use super::*;

    #[cfg(feature = "orm")]
    tokio::task_local! {
        static CONNECTION: sea_orm::DatabaseConnection;
    }

    /// Enable the legacy assertion macros for queries on a selected test
    /// database. Prefer `database::query` for assertions on transactions.
    #[cfg(feature = "orm")]
    pub async fn with_connection<F: std::future::Future>(
        db: sea_orm::DatabaseConnection,
        operations: F,
    ) -> F::Output {
        CONNECTION.scope(db, operations).await
    }

    fn missing_connection() -> DatabaseTestError {
        DatabaseTestError::SetupError(
            "Database assertions require orm and an explicit connection".into(),
        )
    }

    #[cfg(feature = "orm")]
    fn connection() -> Result<sea_orm::DatabaseConnection, DatabaseTestError> {
        CONNECTION
            .try_with(Clone::clone)
            .map_err(|_| missing_connection())
    }

    #[cfg(feature = "orm")]
    fn fields(
        conditions: &HashMap<String, serde_json::Value>,
    ) -> Result<Vec<(&str, sea_orm::Value)>, DatabaseTestError> {
        use serde_json::Value;
        conditions
            .iter()
            .map(|(name, value)| {
                let value = match value {
                    Value::Null => sea_orm::Value::String(None),
                    Value::Bool(value) => (*value).into(),
                    Value::String(value) => value.clone().into(),
                    Value::Number(value) if value.is_i64() => value.as_i64().unwrap().into(),
                    Value::Number(value) if value.is_f64() => value.as_f64().unwrap().into(),
                    _ => {
                        return Err(DatabaseTestError::QueryError(
                            "Unsupported assertion field type".into(),
                        ))
                    }
                };
                Ok((name.as_str(), value))
            })
            .collect()
    }

    pub async fn assert_database_has_raw(
        table: &str,
        conditions: HashMap<String, serde_json::Value>,
    ) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            super::query::assert_has(&connection()?, table, &fields(&conditions)?).await
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (table, conditions);
            Err(missing_connection())
        }
    }

    pub async fn assert_database_missing_raw(
        table: &str,
        conditions: HashMap<String, serde_json::Value>,
    ) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            super::query::assert_missing(&connection()?, table, &fields(&conditions)?).await
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (table, conditions);
            Err(missing_connection())
        }
    }

    pub async fn assert_database_count_raw(
        table: &str,
        expected: usize,
    ) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            super::query::assert_count(&connection()?, table, expected as u64).await
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = (table, expected);
            Err(missing_connection())
        }
    }

    pub async fn assert_database_empty_raw(table: &str) -> Result<(), DatabaseTestError> {
        assert_database_count_raw(table, 0).await
    }

    pub async fn assert_database_not_empty_raw(table: &str) -> Result<(), DatabaseTestError> {
        #[cfg(feature = "orm")]
        {
            if super::query::count_where(&connection()?, table, &[]).await? == 0 {
                return Err(DatabaseTestError::AssertionFailed(
                    "Expected a nonempty database table".into(),
                ));
            }
            Ok(())
        }
        #[cfg(not(feature = "orm"))]
        {
            let _ = table;
            Err(missing_connection())
        }
    }

    pub async fn assert_database_has_partial(
        table: &str,
        conditions: HashMap<String, serde_json::Value>,
    ) -> Result<(), DatabaseTestError> {
        assert_database_has_raw(table, conditions).await
    }
}

/// Macro for asserting a database record exists with Laravel-style syntax
///
/// # Example
///
/// ```ignore
/// use rf_testing::assert_database_has;
///
/// // Assert user exists with specific email
/// assert_database_has!("users", {
///     "email" => "test@example.com",
///     "active" => true
/// }).await?;
/// ```
#[macro_export]
macro_rules! assert_database_has {
    ($table:expr, { $($key:literal => $value:expr),* $(,)? }) => {{
        let mut conditions = ::std::collections::HashMap::new();
        $(
            conditions.insert($key.to_string(), ::serde_json::json!($value));
        )*
        $crate::database::assertions::assert_database_has_raw($table, conditions).await
    }};
}

/// Macro for asserting a database record does NOT exist
///
/// # Example
///
/// ```ignore
/// use rf_testing::assert_database_missing;
///
/// // Assert user was deleted
/// assert_database_missing!("users", {
///     "email" => "deleted@example.com"
/// }).await?;
/// ```
#[macro_export]
macro_rules! assert_database_missing {
    ($table:expr, { $($key:literal => $value:expr),* $(,)? }) => {{
        let mut conditions = ::std::collections::HashMap::new();
        $(
            conditions.insert($key.to_string(), ::serde_json::json!($value));
        )*
        $crate::database::assertions::assert_database_missing_raw($table, conditions).await
    }};
}

/// Macro for asserting exact row count in a table
///
/// # Example
///
/// ```ignore
/// use rf_testing::assert_database_count;
///
/// // Assert exactly 10 users exist
/// assert_database_count!("users", 10).await?;
/// ```
#[macro_export]
macro_rules! assert_database_count {
    ($table:expr, $count:expr) => {{
        $crate::database::assertions::assert_database_count_raw($table, $count).await
    }};
}

/// Macro for asserting a table is empty
///
/// # Example
///
/// ```ignore
/// use rf_testing::assert_database_empty;
///
/// // Assert no users exist
/// assert_database_empty!("users").await?;
/// ```
#[macro_export]
macro_rules! assert_database_empty {
    ($table:expr) => {{
        $crate::database::assertions::assert_database_empty_raw($table).await
    }};
}

/// Run a test against a real connection transaction, always rolling it back.
/// Run migrations before entering, and pass the supplied transaction to every
/// query in the test. SeaORM rolls back if the test future is dropped or panics.
#[cfg(feature = "orm")]
pub async fn with_rollback<T, E>(
    db: &sea_orm::DatabaseConnection,
    test: impl for<'a> FnOnce(
        &'a sea_orm::DatabaseTransaction,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<T, E>> + Send + 'a>,
    >,
) -> Result<Result<T, E>, DatabaseTestError> {
    use sea_orm::TransactionTrait;
    let transaction = db
        .begin()
        .await
        .map_err(|error| DatabaseTestError::TransactionError(error.to_string()))?;
    let outcome = test(&transaction).await;
    transaction
        .rollback()
        .await
        .map_err(|error| DatabaseTestError::TransactionError(error.to_string()))?;
    Ok(outcome)
}

/// Database assertions against a connection or the transaction provided
/// by `with_rollback`. Values are bound and table/column names quoted.
#[cfg(feature = "orm")]
pub mod query {
    use super::DatabaseTestError;
    use sea_orm::{
        sea_query::{Alias, Expr, ExprTrait, Func, Query},
        ConnectionTrait, Value,
    };

    pub async fn assert_count(
        db: &impl ConnectionTrait,
        table: &str,
        expected: u64,
    ) -> Result<(), DatabaseTestError> {
        let count = count_where(db, table, &[]).await?;
        if count != expected {
            return Err(DatabaseTestError::AssertionFailed(format!(
                "Expected {expected} database rows, got {count}"
            )));
        }
        Ok(())
    }

    pub async fn assert_has(
        db: &impl ConnectionTrait,
        table: &str,
        fields: &[(&str, Value)],
    ) -> Result<(), DatabaseTestError> {
        if fields.is_empty() || count_where(db, table, fields).await? == 0 {
            return Err(DatabaseTestError::AssertionFailed(
                "Expected a matching database row".into(),
            ));
        }
        Ok(())
    }

    pub async fn assert_missing(
        db: &impl ConnectionTrait,
        table: &str,
        fields: &[(&str, Value)],
    ) -> Result<(), DatabaseTestError> {
        if fields.is_empty() || count_where(db, table, fields).await? != 0 {
            return Err(DatabaseTestError::AssertionFailed(
                "Unexpected matching database row".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn count_where(
        db: &impl ConnectionTrait,
        table: &str,
        fields: &[(&str, Value)],
    ) -> Result<u64, DatabaseTestError> {
        let mut query = Query::select();
        query
            .from(Alias::new(table))
            .expr_as(Func::count(Expr::cust("*")), Alias::new("count"));
        for (column, value) in fields {
            let column = Expr::col(Alias::new(*column));
            if *value == value.as_null() {
                query.and_where(column.is_null());
            } else {
                query.and_where(column.eq(value.clone()));
            }
        }
        let stmt = db.get_database_backend().build(&query);
        let result = db
            .query_one_raw(stmt)
            .await
            .map_err(|_| DatabaseTestError::QueryError("Could not count database rows".into()))?
            .ok_or_else(|| DatabaseTestError::QueryError("Missing database count".into()))?;
        let count: i64 = result
            .try_get("", "count")
            .map_err(|_| DatabaseTestError::QueryError("Invalid database count".into()))?;
        u64::try_from(count)
            .map_err(|_| DatabaseTestError::QueryError("Invalid database count".into()))
    }
}
