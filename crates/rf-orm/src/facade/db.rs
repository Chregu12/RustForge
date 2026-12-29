//! DB facade providing Laravel-style static database API

use crate::facade::db_manager::{
    global_begin_transaction, global_commit, global_connection_name, global_delete, global_insert,
    global_refresh, global_rollback, global_select, global_set_connection, global_statement,
    global_update,
};
use crate::facade::query_builder::QueryBuilder;
use serde_json::Value;

/// The last phase reached by a failed scoped transaction. Only a failed
/// start guarantees that the application closure never ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransactionPhase {
    Start,
    Work,
    Savepoint,
    Commit,
    Rollback,
}

/// Display and Debug deliberately omit database diagnostics and user input.
pub struct TransactionFailure {
    phase: TransactionPhase,
    detail: String,
}

impl TransactionFailure {
    pub(super) fn at(phase: TransactionPhase) -> impl FnOnce(String) -> Self {
        move |detail| Self { phase, detail }
    }

    pub fn phase(&self) -> TransactionPhase {
        self.phase
    }

    /// Original diagnostic for callers that handle sensitive data. Never
    /// forward this string to an HTTP response, metric or unfiltered log.
    pub fn into_detail(self) -> String {
        self.detail
    }
}

impl std::fmt::Display for TransactionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "transaction failed in phase {:?}", self.phase)
    }
}

impl std::fmt::Debug for TransactionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for TransactionFailure {}

/// The DB facade providing a static-like API for database operations.
///
/// This is the main entry point for database operations in your application.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_orm::DB;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// // Select records
/// let users = DB::select("SELECT * FROM users", &[])?;
///
/// // Insert a record
/// let id = DB::insert("INSERT INTO users (name) VALUES (?)",
///     &["John".into()])?;
///
/// // Update records
/// let affected = DB::update("UPDATE users SET active = ?",
///     &[true.into()])?;
///
/// // Delete records
/// let deleted = DB::delete("DELETE FROM users WHERE id = ?",
///     &[id.into()])?;
///
/// // Use query builder (call .await on terminal methods like .get())
/// let query = DB::table("users")
///     .where_clause("active", "=", true.into());
/// # Ok(())
/// # }
/// ```
pub struct DB;

impl DB {
    /// Execute a select query
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let users = DB::select("SELECT * FROM users WHERE active = ?",
    ///     &[true.into()])?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn select(query: &str, bindings: &[Value]) -> Result<Vec<Value>, String> {
        global_select(query, bindings)
    }

    /// Read from the primary even when a named connection has a replica.
    pub fn select_from_write_connection(
        query: &str,
        bindings: &[Value],
    ) -> Result<Vec<Value>, String> {
        super::db_manager::select_on(query, bindings, true)
    }

    /// Execute an insert query
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let id = DB::insert("INSERT INTO users (name, email) VALUES (?, ?)",
    ///     &["John".into(), "john@example.com".into()])?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn insert(query: &str, bindings: &[Value]) -> Result<u64, String> {
        global_insert(query, bindings)
    }

    /// Execute an update query
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let affected = DB::update("UPDATE users SET active = ? WHERE id = ?",
    ///     &[true.into(), 1.into()])?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn update(query: &str, bindings: &[Value]) -> Result<u64, String> {
        global_update(query, bindings)
    }

    /// Execute a delete query
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let deleted = DB::delete("DELETE FROM users WHERE id = ?",
    ///     &[1.into()])?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn delete(query: &str, bindings: &[Value]) -> Result<u64, String> {
        global_delete(query, bindings)
    }

    /// Execute a statement
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// DB::statement("CREATE TABLE users (id INT, name VARCHAR(255))")?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn statement(query: &str) -> Result<bool, String> {
        global_statement(query)
    }

    /// Get a query builder for a table
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// let users = DB::table("users")
    ///     .where_clause("active", "=", true.into())
    ///     .limit(10)
    ///     .get()
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn table(name: &str) -> QueryBuilder {
        QueryBuilder::new(name)
    }

    /// Reset the database to an empty schema for per-test isolation.
    ///
    /// The `DB` facade is backed by a single process-global SQLite connection, so
    /// tables and rows created by one test stay visible to the next. This is the
    /// RustForge equivalent of Laravel's `RefreshDatabase`: call it at the top of
    /// a `#[tokio::test]` so the test starts from a guaranteed-empty database.
    ///
    /// # Isolation guarantee
    ///
    /// This performs a **full schema reset** (table-clear), not a transaction
    /// rollback: every user table is `DROP`ped, so both its rows and its
    /// definition are gone. The test is then responsible for (re)creating the
    /// tables it needs. Running it on an already-empty database is a no-op.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// // At the top of a test: start from a clean database.
    /// DB::refresh()?;
    /// DB::statement("CREATE TABLE tasks (id INTEGER PRIMARY KEY, title TEXT)")?;
    /// // ... the test now sees only its own rows.
    /// # Ok(())
    /// # }
    /// ```
    pub fn refresh() -> Result<(), String> {
        global_refresh()
    }

    /// Run a transaction scoped to this future. All DB facade calls polled
    /// inside it share the same connection, even across yields. A separately
    /// spawned task uses its own connection. Use [DB::savepoint] for a nested
    /// unit of work on this connection.
    ///
    /// Return `Ok` to commit or `Err` to roll back. Dropping the future
    /// before completion also triggers rollback.
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    /// # async fn example() -> Result<(), String> {
    /// DB::transaction(|| async {
    ///     DB::table("users").where_eq("id", 3).increment("visits", 1).await?;
    ///     Ok(())
    /// }).await
    /// # }
    /// ```
    pub async fn transaction<T, F>(work: impl FnOnce() -> F) -> Result<T, String>
    where
        F: std::future::Future<Output = Result<T, String>>,
    {
        Self::transaction_detailed(work)
            .await
            .map_err(TransactionFailure::into_detail)
    }

    /// Same transaction and cancellation behavior as [DB::transaction],
    /// with an explicit failure phase. A lost commit acknowledgement may
    /// represent a committed change. Do not automatically replay the closure.
    pub async fn transaction_detailed<T, F>(
        work: impl FnOnce() -> F,
    ) -> Result<T, TransactionFailure>
    where
        F: std::future::Future<Output = Result<T, String>>,
    {
        super::db_manager::transaction(work).await
    }

    /// Run one nested unit inside [DB::transaction] on SQLite, PostgreSQL or
    /// MySQL. Returning an error rolls back just that unit. A successful unit
    /// remains subject to the outer commit or rollback. Savepoints can nest.
    ///
    /// Await each unit before using the transaction from a sibling future.
    /// Dropping an unfinished unit in its parent rolls it back. If cleanup
    /// fails or the unit escapes, the parent cannot commit. Avoid statements
    /// that implicitly commit, such as many MySQL schema changes.
    pub async fn savepoint<T, F>(work: impl FnOnce() -> F) -> Result<T, String>
    where
        F: std::future::Future<Output = Result<T, String>>,
    {
        super::db_manager::savepoint::run(work).await
    }

    /// Current facade transaction depth. Zero outside a transaction, one in
    /// the outer transaction, plus one for each enclosing savepoint.
    pub fn transaction_level() -> usize {
        super::db_manager::savepoint::level()
    }

    /// Run a synchronous callback once the outer facade transaction commits.
    /// Without a transaction the callback runs immediately. Callbacks run
    /// in registration order, after the connection is released and sticky
    /// reads are updated. A failed commit, rollback or dropped scope discards
    /// its pending callbacks, including those from nested savepoints.
    ///
    /// The callback runs on the caller's thread. A panic propagates after
    /// the remaining callbacks run and cannot undo a committed write.
    /// Use a transactional outbox for delivery across process failures.
    pub fn after_commit(callback: impl FnOnce() + Send + 'static) -> Result<(), String> {
        super::db_manager::after_commit(callback)
    }

    /// Begin a manual transaction on this thread. Keep the entire operation
    /// synchronous and always end it with `commit` or `rollback`. Spawned
    /// Tokio tasks must use [DB::transaction] instead.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_orm::DB;
    ///
    /// # fn example() -> Result<(), Box<dyn std::error::Error>> {
    /// DB::begin_transaction()?;
    /// // ... perform database operations
    /// DB::commit()?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn begin_transaction() -> Result<(), String> {
        global_begin_transaction()
    }

    /// Reserve SQLite's writer before running synchronous read-modify-write work.
    /// Other drivers open their normal transaction.
    pub fn write_transaction<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        super::db_manager::begin_manual(true)?;
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
            Ok(Ok(value)) => {
                Self::commit()?;
                Ok(value)
            }
            Ok(Err(error)) => {
                Self::rollback()?;
                Err(error)
            }
            Err(panic) => {
                let _ = Self::rollback();
                std::panic::resume_unwind(panic);
            }
        }
    }

    /// Commit the current transaction
    pub fn commit() -> Result<(), String> {
        global_commit()
    }

    /// Rollback the current transaction
    pub fn rollback() -> Result<(), String> {
        global_rollback()
    }

    /// Set the database connection to use. On failure the previous connection
    /// remains active and the error is returned to the caller.
    pub fn connection(name: &str) -> Result<(), String> {
        global_set_connection(name.to_string())
    }

    /// Get the current connection name. It can contain credentials. Do not log it.
    pub fn connection_name() -> String {
        global_connection_name()
    }

    /// The active driver, including the driver pinned to a scoped transaction.
    /// This identifier contains no connection details or credentials.
    pub fn driver_name() -> &'static str {
        use super::db_manager::{dialect, Dialect};
        #[cfg(not(feature = "sqlite"))]
        if Self::connection_name().is_empty() {
            return "unconfigured";
        }
        match dialect() {
            Dialect::Sqlite => "sqlite",
            Dialect::Postgres => "pgsql",
            #[cfg(feature = "mysql")]
            Dialect::MySql => "mysql",
            #[cfg(feature = "sqlserver")]
            Dialect::SqlServer => "sqlserver",
        }
    }

    /// Atomically drop ordinary SQL Server tables inside the confirmed
    /// database and schema. The server rejects cross-schema dependencies.
    #[cfg(feature = "sqlserver")]
    pub fn wipe_sqlserver_schema(database: &str, schema: &str) -> Result<(), String> {
        super::db_manager::wipe_sqlserver_schema(database, schema)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Keep GLOBAL_DB in scope so the type is still reachable from tests that
    // reference it (e.g. to confirm it compiles as RwLock<ConcurrentDB>).
    #[allow(unused_imports)]
    use crate::facade::db_manager::GLOBAL_DB;

    #[test]
    fn test_db_facade_real_roundtrip() {
        // The DB facade talks to a single process-global SQLite connection, so this
        // test uses its own dedicated table to stay independent of other tests.
        DB::statement(
            "CREATE TABLE IF NOT EXISTS facade_users (id INTEGER PRIMARY KEY, name TEXT, active INTEGER)",
        )
        .unwrap();
        DB::statement("DELETE FROM facade_users").unwrap();

        let id = DB::insert(
            "INSERT INTO facade_users (name, active) VALUES (?, ?)",
            &[json!("John"), json!(true)],
        )
        .unwrap();
        assert_eq!(id, 1);

        let rows = DB::select("SELECT name FROM facade_users WHERE id = ?", &[json!(1)]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], json!("John"));

        let updated = DB::update(
            "UPDATE facade_users SET active = ? WHERE id = ?",
            &[json!(false), json!(1)],
        )
        .unwrap();
        assert_eq!(updated, 1);

        let deleted = DB::delete("DELETE FROM facade_users WHERE id = ?", &[json!(1)]).unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(
            DB::select("SELECT id FROM facade_users", &[])
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn test_db_select_on_missing_table_errors() {
        assert!(DB::select("SELECT * FROM definitely_missing_table", &[]).is_err());
    }

    #[test]
    fn test_db_table_builder_is_pure() {
        let builder = DB::table("users").r#where("active", json!(true)).limit(10);

        assert_eq!(builder.table_name(), "users");
        assert_eq!(builder.limit_val(), Some(10));
    }

    #[test]
    fn test_db_connection_name_default() {
        assert_eq!(DB::connection_name(), "default");
    }
}
