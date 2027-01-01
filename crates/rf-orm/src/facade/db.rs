//! DB facade providing Laravel-style static database API

use crate::facade::db_manager::{
    begin_on_thread, global_begin_transaction, global_commit, global_connection_name, global_delete, global_insert,
    global_refresh, global_rollback, global_select, global_statement, global_update,
    try_global_set_connection,
};
use crate::facade::query_builder::QueryBuilder;
use serde_json::Value;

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

/// A script can finish a transaction with a unit block or explicitly request
/// rollback by returning an error. Never treat an Err as a successful value.
pub trait ScriptTransactionOutcome {
    type Value;
    fn into_result(self) -> Result<Self::Value, String>;
}

impl ScriptTransactionOutcome for () {
    type Value = ();
    fn into_result(self) -> Result<(), String> {
        Ok(())
    }
}

impl<T> ScriptTransactionOutcome for Result<T, String> {
    type Value = T;
    fn into_result(self) -> Result<T, String> {
        self
    }
}

impl ScriptDB {
    pub fn transaction<R: ScriptTransactionOutcome>(work: impl FnOnce() -> R) -> R::Value {
        Self::transaction_checked(|| work().into_result())
    }

    pub fn write_transaction<R: ScriptTransactionOutcome>(work: impl FnOnce() -> R) -> R::Value {
        Self::write_transaction_checked(|| work().into_result())
    }
}

#[rf_macros::script_facade(crate::facade::query_builder::ScriptQueryBuilder)]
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

    /// Commit a synchronous group of facade calls together. An error rolls back
    /// the changes. A panic rolls back during unwinding and continues to propagate.
    /// Transactions cannot be nested. Leave commit and rollback to this method.
    ///
    /// ```no_run
    /// use rf_orm::DB;
    /// # fn example() -> Result<(), String> {
    /// let id = DB::transaction(|| {
    ///     let id = DB::insert("INSERT INTO posts (title) VALUES (?)", &["Hello".into()])?;
    ///     DB::insert("INSERT INTO audit (post_id) VALUES (?)", &[id.into()])?;
    ///     Ok(id)
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    #[script_name(transaction_checked)]
    pub fn transaction<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        Self::run_transaction(false, work)
    }

    /// Reserve SQLite's writer before reading data or schema in this transaction.
    ///
    /// Use for startup migrations and read-modify-write operations. Waiting for a
    /// concurrent writer at BEGIN avoids upgrading a stale SQLite read snapshot.
    /// PostgreSQL uses a normal transaction and still needs application-specific
    /// locking for read-modify-write operations. The closure runs once.
    #[script_name(write_transaction_checked)]
    pub fn write_transaction<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
        Self::run_transaction(true, work)
    }

    fn run_transaction<T>(
        reserve_writer: bool,
        work: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        struct RollbackOnUnwind;
        impl Drop for RollbackOnUnwind {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    let _ = global_rollback();
                }
            }
        }

        begin_on_thread(reserve_writer)?;
        let _guard = RollbackOnUnwind;
        match work() {
            Ok(value) => {
                global_commit()?;
                Ok(value)
            }
            Err(error) => {
                global_rollback()
                    .map_err(|rollback| format!("{error} (rollback failed: {rollback})"))?;
                Err(error)
            }
        }
    }

    /// Begin a transaction scoped to the current OS thread.
    /// Keep all calls on that thread through commit or rollback. Do not hold
    /// this transaction across an `.await` or yield to another task.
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

    /// Commit the current transaction
    pub fn commit() -> Result<(), String> {
        global_commit()
    }

    /// Rollback the current transaction
    pub fn rollback() -> Result<(), String> {
        global_rollback()
    }

    /// Switch the process-wide database at startup. Pass a SQLite file path,
    /// `"default"` / `":memory:"` for fresh in-memory SQLite, or a Postgres URL.
    /// Returns an error if setup fails and keeps the previous target and pool.
    /// Propagate this error before accepting traffic to avoid using the wrong DB.
    pub fn connection(name: &str) -> Result<(), String> {
        try_global_set_connection(name.to_string())
    }

    /// Get the current connection name. It can contain credentials. Do not log it.
    pub fn connection_name() -> String {
        global_connection_name()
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
        assert_eq!(DB::select("SELECT id FROM facade_users", &[]).unwrap().len(), 0);
    }

    #[test]
    fn test_db_select_on_missing_table_errors() {
        assert!(DB::select("SELECT * FROM definitely_missing_table", &[]).is_err());
    }

    #[test]
    fn test_db_table_builder_is_pure() {
        let builder = DB::table("users")
            .r#where("active", json!(true))
            .limit(10);

        assert_eq!(builder.table_name(), "users");
        assert_eq!(builder.limit_val(), Some(10));
    }

    #[test]
    fn test_db_connection_name_default() {
        assert_eq!(DB::connection_name(), "default");
    }
}
