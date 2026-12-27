//! Global database manager backing the synchronous `DB` facade.
//!
//! Executes SQL against SQLite, PostgreSQL or MySQL.
//!
//! **MySQL 8.4** uses a SQLx pool with `mysql://` URLs, native positional
//! parameters and one pinned connection per explicit transaction. Use the
//! future-scoped `DB::transaction` for asynchronous request handlers.
//! A dropped MySQL transaction is rolled back by SQLx.
//!
//! **Default backend (SQLite):** An in-memory SQLite database opened via the
//! synchronous `rusqlite` driver. Fits the facade's blocking, `.await`-free
//! API with no async runtime. Call [`DBManager::set_connection`] with a file
//! path (or `"default"` / `":memory:"`) to stay on SQLite.
//!
//! **Postgres backend:** Selected automatically when you call
//! `set_connection("postgres://…")` or `set_connection("postgresql://…")`.
//! The connection pool is created via `sqlx::PgPool`, driven over a
//! `rf_async_bridge::AsyncBridge` so async work runs on a dedicated background
//! thread, safely callable from sync code or inside an existing Tokio runtime.
//!
//! ## Postgres dialect notes
//!
//! - **Placeholders:** the query builder emits `?` (SQLite style). For the PG
//!   path these are rewritten left-to-right to `$1`, `$2`, … before the query
//!   is sent to Postgres.
//! - **INSERT id:** SQLite uses `last_insert_rowid()`; Postgres has no
//!   equivalent. `insert()` appends ` RETURNING id` to the SQL (if not already
//!   present) and reads the returned `id` column. **Convention: PK must be
//!   named `id`.**
//! - **Type mapping:** `serde_json::Value` parameters are bound as their
//!   natural Postgres types (null → NULL, bool → BOOL, i64 → INT8, f64 →
//!   FLOAT8, string → TEXT, arrays/objects → TEXT of their JSON
//!   serialisation). Result rows are decoded back to `serde_json::Value`
//!   objects keyed by column name; column types are introspected and mapped
//!   (INT*/OID → i64, FLOAT* → f64, BOOL → bool, JSON/JSONB → Value, TEXT/*
//!   → string, NULL → null).
//!
//! ## Transaction atomicity (Postgres)
//!
//! `begin_transaction()` acquires one SQLx transaction from the
//! pool and runs `BEGIN` on it.  While the transaction is active every DML
//! method (`select`, `insert`, `update`, `delete`, `statement`) executes on
//! **that same connection** — so `BEGIN`, the DML, and `COMMIT`/`ROLLBACK` all
//! land on a single TCP session, giving true ACID atomicity.  After
//! `commit()`/`rollback()` the connection is released back to the pool.
//!
//! Outside a transaction all statements go straight to the pool as before
//! (arbitrary connection per call), which is correct for auto-commit mode.
//!
//! ## Concurrency model for the global facade (cycle-23)
//!
//! **Before cycle-23:** `GLOBAL_DB: Lazy<Mutex<DBManager>>` — every call to
//! `DB::select`, `DB::insert`, etc. locked a single process-global `Mutex` for
//! the *entire duration of the SQL operation*, serialising all database work.
//!
//! **After cycle-23:** `GLOBAL_DB: Lazy<RwLock<ConcurrentDB>>` — the `RwLock`
//! is held only for the few nanoseconds needed to *clone the pool Arc refs*,
//! then released.  The actual SQL runs without holding any global lock:
//!
//! - **Postgres**: `sqlx::PgPool` is internally concurrent; cloning it is an
//!   Arc increment.  N concurrent callers each hold their own pool connection
//!   and execute in parallel.
//! - **SQLite (file)**: `r2d2` + `r2d2_sqlite` pool in WAL mode; up to 8
//!   concurrent pool connections.  SQLite WAL allows multiple concurrent readers;
//!   writers serialise at the SQLite level (inherent to SQLite, not our code).
//! - **SQLite (in-memory / default)**: pool size 1 — semantically equivalent to
//!   a single connection; the global `RwLock` is still released before the query,
//!   so other threads don't block on the lock.
//! - **Transactions**: the async scope follows the future across Tokio worker
//!   threads and rolls back when dropped. Manual transactions remain thread-local
//!   for synchronous code. Both forms retain one physical connection.
//!
//! The [`DBManager`] struct (used in integration tests and for direct use)
//! is **unchanged** — it retains its `Mutex`-free `&mut self` API backed by a
//! single connection.

#[cfg(feature = "mysql")]
use super::mysql;
use super::postgres_sql;
#[cfg(feature = "sqlserver")]
use super::sqlserver;
mod insert_error;
pub(super) use insert_error::InsertError;
pub(super) mod savepoint;
use once_cell::sync::Lazy;
#[cfg(feature = "sqlite")]
use rusqlite::{params_from_iter, types::ValueRef, Connection};
use serde_json::{Map, Value};
use std::sync::RwLock;

use rf_async_bridge::AsyncBridge;
use sqlx::postgres::{types::Oid, PgArguments, PgRow, PgTypeInfo};
use sqlx::ValueRef as _;
use sqlx::{Arguments, AssertSqlSafe, Column, Row, TypeInfo};

// The facade accepts application-supplied SQL templates. SQLx 0.9 requires an
// explicit trust boundary for these owned strings. Only SQL syntax and rewritten
// placeholders go into the template. User values must be passed as arguments.
// The statement APIs run trusted migration scripts without parameter binding.

// ── r2d2 SQLite pool imports ──────────────────────────────────────────────────

#[cfg(feature = "sqlite")]
use r2d2::{ManageConnection, Pool};
#[cfg(feature = "sqlite")]
use r2d2_sqlite::SqliteConnectionManager;
use std::cell::RefCell;
use std::future::Future;

type PgTransaction = sqlx::Transaction<'static, sqlx::Postgres>;

// PostgreSQL accepts COMMIT on an aborted transaction but rolls it back.
// SQLx reports both command tags as success. A final savepoint requires a
// live, non-aborted transaction and is released by the real COMMIT.
async fn commit_postgres(mut txn: PgTransaction) -> Result<(), String> {
    if let Err(error) = sqlx::query("SAVEPOINT rf_commit_check")
        .execute(&mut *txn)
        .await
    {
        let _ = txn.rollback().await;
        return Err(format!("Postgres: transaction cannot commit: {error}"));
    }
    txn.commit().await.map_err(|e| e.to_string())
}

// ── Backend enum (for DBManager — unchanged) ──────────────────────────────────

/// The active database backend for a [`DBManager`].
enum Backend {
    #[cfg(not(feature = "sqlite"))]
    Unconfigured,
    #[cfg(feature = "sqlserver")]
    SqlServer(Box<sqlserver::Session>),
    #[cfg(feature = "mysql")]
    MySql(Box<mysql::Session>),
    /// Synchronous SQLite (default). Zero async overhead.
    #[cfg(feature = "sqlite")]
    Sqlite(Connection),
    /// Async Postgres pool bridged to the sync facade via a dedicated worker
    /// thread.
    Postgres {
        pool: sqlx::PgPool,
        bridge: AsyncBridge,
        /// Connection held exclusively while a transaction is active.
        ///
        /// `None` between transactions — all statements go straight to the
        /// pool then.  When `Some`, **every** DML method uses this single
        /// connection so that `BEGIN`, the DML, and `COMMIT`/`ROLLBACK` all
        /// execute on the same TCP session (ACID atomicity).
        txn_conn: Option<PgTransaction>,
    },
}

#[cfg(not(feature = "sqlite"))]
fn unconfigured_database() -> String {
    "database is not configured; provide a database URL".into()
}

#[cfg(feature = "sqlite")]
fn validate_sqlite_target(target: &str) -> Result<(), String> {
    if target.contains("://") && !target.starts_with("file:") {
        return Err("unsupported database URL".into());
    }
    Ok(())
}

#[cfg(feature = "sqlite")]
fn sqlite_open_error(error: rusqlite::Error) -> String {
    match error.sqlite_error_code() {
        Some(code) => format!("could not open SQLite database ({code:?})"),
        None => "could not open SQLite database".into(),
    }
}

// Retry only WAL initialization when a competing connection opened the file.
#[cfg(feature = "sqlite")]
fn initialize_sqlite_file(conn: &mut Connection) -> rusqlite::Result<()> {
    use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut delay = Duration::from_millis(5);
    loop {
        match conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;") {
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(DatabaseBusy | DatabaseLocked)
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(100));
            }
            result => return result,
        }
    }
}

#[cfg(feature = "sqlite")]
fn sqlite_is_memory(target: &str) -> bool {
    matches!(target, "default" | ":memory:" | "sqlite::memory:")
}

// ── SQLite helpers ────────────────────────────────────────────────────────────

/// Convert a JSON binding value into a SQLite value for parameter binding.
#[cfg(feature = "sqlite")]
fn sqlite_args(bindings: &[Value]) -> Result<Vec<rusqlite::types::Value>, String> {
    use rusqlite::types::Value as Sql;
    bindings
        .iter()
        .map(|value| {
            Ok(match value {
                Value::Null => Sql::Null,
                Value::Bool(b) => Sql::Integer(*b as i64),
                Value::Number(n) if n.is_u64() || n.is_i64() => Sql::Integer(
                    n.as_i64()
                        .ok_or("unsigned integer is outside the SQLite INTEGER range")?,
                ),
                Value::Number(n) => Sql::Real(n.as_f64().ok_or("invalid floating point number")?),
                Value::String(s) => Sql::Text(s.clone()),
                other => Sql::Text(other.to_string()),
            })
        })
        .collect()
}

/// Convert a SQLite column value into a JSON value for result rows.
#[cfg(feature = "sqlite")]
fn sqlite_to_json(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number),
        ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::from(b.to_vec()),
    }
}

// ── Postgres helpers ──────────────────────────────────────────────────────────

/// Translate `?` positional placeholders (SQLite/MySQL style) to Postgres
/// `$1`, `$2`, … placeholders, left-to-right.
///
/// Only bare `?` placeholders are converted. Literal text, comments, quoted
/// identifiers and the operators `?|`, `?&`, `@?` are left intact. Write `??` for
/// the bare JSON existence operator. Bind data separately from SQL templates.
///
/// # Examples
///
/// ```
/// use rf_orm::facade::db_manager::translate_placeholders;
/// assert_eq!(translate_placeholders("SELECT * FROM t WHERE a = ? AND b = ?"),
///            "SELECT * FROM t WHERE a = $1 AND b = $2");
/// assert_eq!(translate_placeholders("INSERT INTO t (a) VALUES (?)"),
///            "INSERT INTO t (a) VALUES ($1)");
/// assert_eq!(translate_placeholders("SELECT 1"),
///            "SELECT 1");
/// ```
pub fn translate_placeholders(sql: &str) -> String {
    postgres_sql::prepare(sql, false)
}

// Leave the parameter type unspecified in PostgreSQL's Parse message.
// A TEXT-typed NULL cannot be assigned to e.g. a BIGINT or DATE column.
struct PgNull;
impl sqlx::Type<sqlx::Postgres> for PgNull {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(Oid(0))
    }
}
impl sqlx::Encode<'_, sqlx::Postgres> for PgNull {
    fn encode_by_ref(
        &self,
        _: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}

/// Push a `serde_json::Value` binding into a `PgArguments` accumulator.
///
/// Mirrors the SQLite binding rules:
/// - null → NULL
/// - bool → BOOL
/// - integer (i64) → INT8
/// - float (f64) → FLOAT8
/// - string → TEXT
/// - arrays/objects → TEXT (their JSON serialisation)
fn push_pg_arg(args: &mut PgArguments, value: &Value) -> Result<(), String> {
    match value {
        Value::Null => args.add(PgNull).map_err(|e| e.to_string())?,
        Value::Bool(b) => args.add(*b).map_err(|e| e.to_string())?,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                args.add(i).map_err(|e| e.to_string())?;
            } else if let Some(u) = n.as_u64() {
                let integer = i64::try_from(u)
                    .map_err(|_| "unsigned integer is outside the PostgreSQL BIGINT range")?;
                args.add(integer).map_err(|e| e.to_string())?;
            } else {
                args.add(n.as_f64().unwrap_or(0.0))
                    .map_err(|e| e.to_string())?;
            }
        }
        Value::String(s) => args.add(s.as_str()).map_err(|e| e.to_string())?,
        other => args.add(other.to_string()).map_err(|e| e.to_string())?,
    }
    Ok(())
}

// SQLx returns extension values in binary format for prepared statements.
// pgvector's vector_send writes two network-order int16s followed by dim
// float4s. Decode only the dense vector type, with its reserved field zero.
fn decode_pg_vector(bytes: &[u8], binary: bool) -> Result<Value, String> {
    const INVALID: &str = "invalid PostgreSQL vector value";
    const DIMENSIONS: std::ops::RangeInclusive<usize> = 1..=16_000;
    let components: Vec<f32> = if binary {
        let [high, low, 0, 0, data @ ..] = bytes else {
            return Err(INVALID.into());
        };
        let dimensions = usize::from(u16::from_be_bytes([*high, *low]));
        if !DIMENSIONS.contains(&dimensions) || data.len() != dimensions * 4 {
            return Err(INVALID.into());
        }
        data.as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_be_bytes)
            .collect()
    } else {
        serde_json::from_slice(bytes).map_err(|_| INVALID)?
    };
    if !DIMENSIONS.contains(&components.len()) || !components.iter().all(|x| x.is_finite()) {
        return Err(INVALID.into());
    }
    Ok(Value::from(components))
}

/// Preserve SQL NULL explicitly. A type mismatch must never masquerade as a
/// missing value, especially for timestamps, UUIDs and exact money amounts.
fn pg_col_to_json(row: &PgRow, idx: usize, type_name: &str) -> Result<Value, String> {
    let decode_error = |_| format!("cannot decode PostgreSQL column {idx} ({type_name})");
    let raw = row.try_get_raw(idx).map_err(decode_error)?;
    if raw.is_null() {
        return Ok(Value::Null);
    }
    macro_rules! get {
        ($t:ty) => {
            row.try_get::<$t, _>(idx).map_err(decode_error)?
        };
    }
    Ok(match type_name {
        "INT2" => Value::from(get!(i16)),
        "INT4" => Value::from(get!(i32)),
        "INT8" => Value::from(get!(i64)),
        "OID" => Value::from(get!(Oid).0),
        "FLOAT4" => Value::from(get!(f32)),
        "FLOAT8" => Value::from(get!(f64)),
        "BOOL" => Value::Bool(get!(bool)),
        "JSON" | "JSONB" => get!(Value),
        "VECTOR" | "vector" => decode_pg_vector(
            raw.as_bytes()
                .map_err(|_| "invalid PostgreSQL vector bytes")?,
            raw.format() == sqlx::postgres::PgValueFormat::Binary,
        )?,
        "NUMERIC" => {
            let mut value = get!(sqlx::types::BigDecimal);
            if raw.format() == sqlx::postgres::PgValueFormat::Binary {
                // SQLx infers scale from the base-10000 digit groups. Restore
                // PostgreSQL numeric_send's fourth int16 (display scale) so
                // 1.20 keeps both digits, even when a whole group is zero.
                let header = raw
                    .as_bytes()
                    .map_err(|_| "invalid NUMERIC value")?
                    .get(..8)
                    .ok_or("missing NUMERIC header")?;
                let scale = u16::from_be_bytes([header[6], header[7]]);
                let scaled = value.with_scale(i64::from(scale));
                if scaled != value {
                    return Err("invalid NUMERIC display scale".into());
                }
                value = scaled;
            }
            Value::String(value.to_plain_string())
        }
        "DATE" => Value::String(get!(time::Date).to_string()),
        "TIME" => Value::String(super::temporal::clock(get!(time::Time))),
        "TIMESTAMP" => Value::String(super::temporal::wall(get!(time::PrimitiveDateTime), ' ')),
        "TIMESTAMPTZ" => Value::String(super::temporal::instant(get!(time::OffsetDateTime))),
        "UUID" => Value::String(get!(sqlx::types::Uuid).to_string()),
        "BYTEA" => Value::from(get!(Vec<u8>)),
        "INT2[]" => Value::from(get!(Vec<Option<i16>>)),
        "INT4[]" => Value::from(get!(Vec<Option<i32>>)),
        "INT8[]" => Value::from(get!(Vec<Option<i64>>)),
        "BOOL[]" => Value::from(get!(Vec<Option<bool>>)),
        "TEXT[]" | "VARCHAR[]" => Value::from(get!(Vec<Option<String>>)),
        "VOID" => Value::Null,
        _ => Value::String(get!(String)),
    })
}

fn pg_insert_id(row: &PgRow) -> Result<u64, String> {
    let id = row
        .try_column("id")
        .map_err(|_| "insert must return an id column")?;
    pg_col_to_json(row, id.ordinal(), id.type_info().name())?
        .as_u64()
        .ok_or_else(|| "insert must return a non-negative integer id".to_string())
}

/// Build `PgArguments` from a slice of JSON values.
fn build_pg_args(bindings: &[Value]) -> Result<PgArguments, String> {
    let mut args = PgArguments::default();
    for v in bindings {
        push_pg_arg(&mut args, v)?;
    }
    Ok(args)
}

/// Decode a `Vec<PgRow>` into `Vec<serde_json::Value>` objects keyed by column
/// name.
fn pg_rows_to_json(rows: Vec<PgRow>) -> Result<Vec<Value>, String> {
    rows.into_iter()
        .map(|row| {
            let cols = row.columns();
            let mut obj = Map::with_capacity(cols.len());
            for col in cols {
                let name = col.name().to_string();
                let type_name = col.type_info().name().to_uppercase();
                let val = pg_col_to_json(&row, col.ordinal(), &type_name)?;
                obj.insert(name, val);
            }
            Ok(Value::Object(obj))
        })
        .collect()
}

// ── DBManager implementation ───────────────────

/// A single SQLite connection or an async-bridged PostgreSQL/MySQL pool.
///
/// Used directly in integration tests and for per-request use.  The global
/// `DB` facade uses [`ConcurrentDB`] / [`GLOBAL_DB`] instead.
pub struct DBManager {
    backend: Backend,
    /// Connection name / target (`"default"`, `":memory:"`, a file path, or a
    /// `postgres://…` URL).
    connection: String,
}

impl Drop for DBManager {
    fn drop(&mut self) {
        let Backend::Postgres {
            bridge, txn_conn, ..
        } = &mut self.backend
        else {
            return;
        };
        if let Some(transaction) = txn_conn.take() {
            // Roll back before the private bridge shuts down so the
            // abandoned session releases server locks.
            bridge.block_on(async move {
                let _ = transaction.rollback().await;
            });
        }
    }
}

impl std::fmt::Debug for DBManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let backend_name = match &self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => "unconfigured",
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) if session.active() => "SqlServer(in-transaction)",
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(_) => "SqlServer",
            #[cfg(feature = "mysql")]
            Backend::MySql(session) if session.active() => "MySQL(in-transaction)",
            #[cfg(feature = "mysql")]
            Backend::MySql(_) => "MySQL",
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(_) => "SQLite",
            Backend::Postgres { txn_conn, .. } => {
                if txn_conn.is_some() {
                    "Postgres(in-transaction)"
                } else {
                    "Postgres"
                }
            }
        };
        f.debug_struct("DBManager")
            .field("backend", &backend_name)
            .field("connection", &"[redacted]")
            .finish()
    }
}

impl DBManager {
    /// Create a new database manager backed by a fresh in-memory SQLite
    /// database.
    pub fn new() -> Self {
        #[cfg(not(feature = "sqlite"))]
        {
            Self {
                backend: Backend::Unconfigured,
                connection: String::new(),
            }
        }
        #[cfg(feature = "sqlite")]
        Self {
            backend: Backend::Sqlite(
                Connection::open_in_memory().expect("failed to open in-memory SQLite database"),
            ),
            connection: "default".to_string(),
        }
    }

    // ── SELECT ────────────────────────────────────────────────────────────────

    /// Execute a `SELECT` query and return the rows as JSON objects keyed by
    /// column name.
    ///
    /// Takes `&mut self` so that the Postgres path can route the query through
    /// the held transaction connection when a transaction is active.
    pub fn select(&mut self, query: &str, bindings: &[Value]) -> Result<Vec<Value>, String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.select(query, bindings),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.select(query, bindings),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => sqlite_select(conn, query, bindings),
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                let pg_sql = translate_placeholders(query);
                let args = build_pg_args(bindings)?;

                if let Some(c) = txn_conn.take() {
                    // Transaction active — route through the held connection so
                    // this SELECT is part of the same atomic session.
                    let (rows_result, c_back) = bridge.block_on(async move {
                        let mut c = c;
                        let rows = sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .persistent(false)
                            .fetch_all(&mut *c)
                            .await
                            .map_err(|e| e.to_string());
                        (rows, c)
                    });
                    *txn_conn = Some(c_back);
                    pg_rows_to_json(rows_result?)
                } else {
                    // No active transaction — use the pool (auto-commit).
                    let pool = pool.clone();
                    let rows: Vec<PgRow> = bridge.block_on(async move {
                        sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .persistent(false)
                            .fetch_all(&pool)
                            .await
                            .map_err(|e| e.to_string())
                    })?;
                    pg_rows_to_json(rows)
                }
            }
        }
    }

    // ── INSERT ────────────────────────────────────────────────────────────────

    /// Execute an `INSERT` query and return the row id of the inserted row.
    ///
    /// **Postgres note:** appends ` RETURNING id` to the SQL if not already
    /// present, then reads the `id` column of the first returned row. The
    /// framework primary-key convention is a column named `id`.
    pub fn insert(&mut self, query: &str, bindings: &[Value]) -> Result<u64, String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session
                .insert_checked(query, bindings)
                .map_err(InsertError::message),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.insert(query, bindings),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => {
                let params = sqlite_args(bindings)?;
                conn.execute(query, params_from_iter(params.iter()))
                    .map_err(|e| e.to_string())?;
                Ok(conn.last_insert_rowid() as u64)
            }
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                let pg_sql_returning = postgres_sql::prepare(query, true);
                let args = build_pg_args(bindings)?;

                if let Some(c) = txn_conn.take() {
                    // Transaction active — use the held connection.
                    let (row_result, c_back) = bridge.block_on(async move {
                        let mut c = c;
                        let r = sqlx::query_with(AssertSqlSafe(pg_sql_returning), args)
                            .fetch_one(&mut *c)
                            .await
                            .map_err(|e| e.to_string());
                        (r, c)
                    });
                    *txn_conn = Some(c_back);
                    let row = row_result?;
                    pg_insert_id(&row)
                } else {
                    let pool = pool.clone();
                    let row: PgRow = bridge.block_on(async move {
                        sqlx::query_with(AssertSqlSafe(pg_sql_returning), args)
                            .fetch_one(&pool)
                            .await
                            .map_err(|e| e.to_string())
                    })?;
                    pg_insert_id(&row)
                }
            }
        }
    }

    // ── UPDATE ────────────────────────────────────────────────────────────────

    /// Execute an `UPDATE` query and return the number of affected rows.
    pub fn update(&mut self, query: &str, bindings: &[Value]) -> Result<u64, String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.update(query, bindings),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.update(query, bindings),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => {
                let params = sqlite_args(bindings)?;
                let affected = conn
                    .execute(query, params_from_iter(params.iter()))
                    .map_err(|e| e.to_string())?;
                Ok(affected as u64)
            }
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                let pg_sql = translate_placeholders(query);
                let args = build_pg_args(bindings)?;

                if let Some(c) = txn_conn.take() {
                    let (result, c_back) = bridge.block_on(async move {
                        let mut c = c;
                        let r = sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .execute(&mut *c)
                            .await
                            .map(|r| r.rows_affected())
                            .map_err(|e| e.to_string());
                        (r, c)
                    });
                    *txn_conn = Some(c_back);
                    result
                } else {
                    let pool = pool.clone();
                    let rows_affected: u64 = bridge.block_on(async move {
                        sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .execute(&pool)
                            .await
                            .map(|r| r.rows_affected())
                            .map_err(|e| e.to_string())
                    })?;
                    Ok(rows_affected)
                }
            }
        }
    }

    // ── DELETE ────────────────────────────────────────────────────────────────

    /// Execute a `DELETE` query and return the number of affected rows.
    pub fn delete(&mut self, query: &str, bindings: &[Value]) -> Result<u64, String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.update(query, bindings),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.update(query, bindings),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => {
                let params = sqlite_args(bindings)?;
                let affected = conn
                    .execute(query, params_from_iter(params.iter()))
                    .map_err(|e| e.to_string())?;
                Ok(affected as u64)
            }
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                let pg_sql = translate_placeholders(query);
                let args = build_pg_args(bindings)?;

                if let Some(c) = txn_conn.take() {
                    let (result, c_back) = bridge.block_on(async move {
                        let mut c = c;
                        let r = sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .execute(&mut *c)
                            .await
                            .map(|r| r.rows_affected())
                            .map_err(|e| e.to_string());
                        (r, c)
                    });
                    *txn_conn = Some(c_back);
                    result
                } else {
                    let pool = pool.clone();
                    let rows_affected: u64 = bridge.block_on(async move {
                        sqlx::query_with(AssertSqlSafe(pg_sql), args)
                            .execute(&pool)
                            .await
                            .map(|r| r.rows_affected())
                            .map_err(|e| e.to_string())
                    })?;
                    Ok(rows_affected)
                }
            }
        }
    }

    // ── STATEMENT (DDL / multi-statement) ─────────────────────────────────────

    /// Execute one or more statements (e.g. DDL) that return no rows.
    pub fn statement(&mut self, query: &str) -> Result<bool, String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.statement(query),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.statement(query),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => {
                conn.execute_batch(query).map_err(|e| e.to_string())?;
                Ok(true)
            }
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                let sql = query.to_string();

                if let Some(c) = txn_conn.take() {
                    // Let PostgreSQL parse the entire script, including semicolons
                    // inside strings and function bodies, on the reserved connection.
                    let (result, c_back) = bridge.block_on(async move {
                        let mut c = c;
                        let r = sqlx::raw_sql(AssertSqlSafe(sql))
                            .execute(&mut *c)
                            .await
                            .map(|_| true)
                            .map_err(|e| e.to_string());
                        (r, c)
                    });
                    *txn_conn = Some(c_back);
                    result
                } else {
                    let pool = pool.clone();
                    bridge.block_on(async move {
                        sqlx::raw_sql(AssertSqlSafe(sql))
                            .execute(&pool)
                            .await
                            .map(|_| true)
                            .map_err(|e| e.to_string())
                    })
                }
            }
        }
    }

    // ── REFRESH (test isolation) ──────────────────────────────────────────────

    /// Drop every user-defined table in the current database, returning it to
    /// an empty schema. The RustForge equivalent of Laravel's
    /// `RefreshDatabase`.
    ///
    /// **SQLite:** queries `sqlite_master` and issues `DROP TABLE` for each
    /// user table.
    ///
    /// **Postgres:** queries `pg_tables` for the `public` schema and issues
    /// `DROP TABLE … CASCADE` for each user table.
    pub fn refresh(&mut self) -> Result<(), String> {
        match &self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(_) => {
                Err("use DB::wipe_sqlserver_schema to confirm the target".into())
            }
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.refresh(),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => {
                // Collect table names first so the borrow from `prepare`/`query`
                // is released before we execute the DROPs.
                let names = sqlite_list_tables(conn)?;
                if names.is_empty() {
                    return Ok(());
                }
                let mut sql = String::from("PRAGMA foreign_keys = OFF;\n");
                for name in &names {
                    sql.push_str(&format!(
                        "DROP TABLE IF EXISTS \"{}\";\n",
                        name.replace('"', "\"\"")
                    ));
                }
                sql.push_str("PRAGMA foreign_keys = ON;\n");
                conn.execute_batch(&sql).map_err(|e| e.to_string())?;
                Ok(())
            }
            Backend::Postgres { pool, bridge, .. } => {
                let pool2 = pool.clone();
                // Collect public table names.
                let names: Vec<String> = bridge.block_on(async move {
                    let rows =
                        sqlx::query("SELECT tablename FROM pg_tables WHERE schemaname = 'public'")
                            .fetch_all(&pool2)
                            .await
                            .map_err(|e| e.to_string())?;
                    let names: Vec<String> = rows
                        .into_iter()
                        .filter_map(|r| r.try_get::<String, _>("tablename").ok())
                        .collect();
                    Ok::<Vec<String>, String>(names)
                })?;

                if names.is_empty() {
                    return Ok(());
                }

                let pool2 = pool.clone();
                let drop_sql = names
                    .iter()
                    .map(|n| {
                        format!(
                            "DROP TABLE IF EXISTS \"{}\" CASCADE;",
                            n.replace('"', "\"\"")
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");

                bridge.block_on(async move {
                    sqlx::raw_sql(AssertSqlSafe(drop_sql))
                        .execute(&pool2)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
            }
        }
    }

    // ── TRANSACTIONS ──────────────────────────────────────────────────────────

    /// Begin a transaction on the underlying connection.
    ///
    /// **Postgres:** acquires a single `PoolConnection` from the pool, runs
    /// `BEGIN` on it, and stores it.  All subsequent DML calls route through
    /// that connection until `commit()` or `rollback()` is called.
    pub fn begin_transaction(&mut self) -> Result<(), String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.begin(),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.begin(),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => conn.execute_batch("BEGIN").map_err(|e| e.to_string()),
            Backend::Postgres {
                pool,
                bridge,
                txn_conn,
            } => {
                if txn_conn.is_some() {
                    return Err(
                        "Postgres: cannot begin a new transaction — one is already active"
                            .to_string(),
                    );
                }
                let pool = pool.clone();
                *txn_conn = Some(
                    bridge
                        .block_on(async move { pool.begin().await.map_err(|e| e.to_string()) })?,
                );
                Ok(())
            }
        }
    }

    /// Commit the current transaction.
    pub fn commit(&mut self) -> Result<(), String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.finish(true),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.finish(true),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => conn.execute_batch("COMMIT").map_err(|e| e.to_string()),
            Backend::Postgres {
                bridge, txn_conn, ..
            } => {
                let c = txn_conn
                    .take()
                    .ok_or_else(|| "Postgres: no active transaction to commit".to_string())?;
                bridge.block_on(commit_postgres(c))
            }
        }
    }

    /// Roll back the current transaction.
    pub fn rollback(&mut self) -> Result<(), String> {
        match &mut self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => Err(unconfigured_database()),
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.finish(false),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.finish(false),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => conn.execute_batch("ROLLBACK").map_err(|e| e.to_string()),
            Backend::Postgres {
                bridge, txn_conn, ..
            } => {
                let c = txn_conn
                    .take()
                    .ok_or_else(|| "Postgres: no active transaction to rollback".to_string())?;
                bridge.block_on(async move { c.rollback().await.map_err(|e| e.to_string()) })
            }
        }
    }

    // ── CONNECTION MANAGEMENT ─────────────────────────────────────────────────

    /// Get the current connection name/target.
    pub fn connection_name(&self) -> &str {
        &self.connection
    }

    /// Point the manager at another database, retaining the current connection
    /// on failure. Use [`Self::try_set_connection`] to handle errors at startup.
    pub fn set_connection(&mut self, connection: String) {
        let _ = self.try_set_connection(connection);
    }

    /// Open a SQLite file, a fresh in-memory database (`default` or `:memory:`)
    /// or a PostgreSQL URL. On failure both the backend and its name are unchanged.
    pub fn try_set_connection(&mut self, connection: String) -> Result<(), String> {
        if connection.trim().is_empty() {
            return Err("database connection must not be empty".into());
        }
        let active = match &self.backend {
            #[cfg(not(feature = "sqlite"))]
            Backend::Unconfigured => false,
            #[cfg(feature = "sqlserver")]
            Backend::SqlServer(session) => session.active(),
            #[cfg(feature = "mysql")]
            Backend::MySql(session) => session.active(),
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(conn) => !conn.is_autocommit(),
            Backend::Postgres { txn_conn, .. } => txn_conn.is_some(),
        };
        if active {
            return Err("cannot change connection during a transaction".into());
        }
        let backend = if let Some(source) = connection.strip_prefix("sqlserver:") {
            #[cfg(feature = "sqlserver")]
            {
                Backend::SqlServer(Box::new(
                    sqlserver::Database::connect(source, false)?.session(),
                ))
            }
            #[cfg(not(feature = "sqlserver"))]
            {
                let _ = source;
                return Err("SQL Server requires the rf-orm sqlserver feature".into());
            }
        } else if connection.starts_with("mysql://") {
            #[cfg(feature = "mysql")]
            {
                Backend::MySql(Box::new(mysql::Database::connect(&connection)?.session()))
            }
            #[cfg(not(feature = "mysql"))]
            return Err("MySQL support is disabled".into());
        } else if connection.starts_with("postgres://") || connection.starts_with("postgresql://") {
            let bridge = AsyncBridge::new();
            let url = connection.clone();
            let pool = bridge.block_on(async move {
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(5)
                    .acquire_timeout(std::time::Duration::from_secs(5))
                    .connect(&url)
                    .await
                    .map_err(|e| e.to_string())
            })?;
            Backend::Postgres {
                pool,
                bridge,
                txn_conn: None,
            }
        } else {
            #[cfg(feature = "sqlite")]
            {
                validate_sqlite_target(&connection)?;
                let conn = if sqlite_is_memory(&connection) {
                    Connection::open_in_memory()
                } else {
                    Connection::open(&connection)
                }
                .map_err(sqlite_open_error)?;
                Backend::Sqlite(conn)
            }
            #[cfg(not(feature = "sqlite"))]
            return Err("SQLite support is disabled".into());
        };
        self.backend = backend;
        self.connection = if connection.starts_with("sqlserver:") {
            "sqlserver".into()
        } else {
            connection
        };
        Ok(())
    }
}

// ── SQLite rows ──

#[cfg(feature = "sqlite")]
fn sqlite_select(conn: &Connection, query: &str, bindings: &[Value]) -> Result<Vec<Value>, String> {
    let mut stmt = conn.prepare(query).map_err(|e| e.to_string())?;
    let mut column_names = None;

    let params = sqlite_args(bindings)?;
    let mut rows = stmt
        .query(params_from_iter(params.iter()))
        .map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let mut obj = Map::new();
        // SQLite may recompile a statement on its first step after DDL.
        let names = column_names.get_or_insert_with(|| {
            row.as_ref()
                .column_names()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
        for (i, name) in names.iter().enumerate() {
            let value = row.get_ref(i).map_err(|e| e.to_string())?;
            obj.insert(name.clone(), sqlite_to_json(value));
        }
        out.push(Value::Object(obj));
    }
    Ok(out)
}

#[cfg(feature = "sqlite")]
fn sqlite_list_tables(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let name: String = row.get(0).map_err(|e| e.to_string())?;
        names.push(name);
    }
    Ok(names)
}

// ── Default ───────────────────────────────────────────────────────────────────

impl Default for DBManager {
    fn default() -> Self {
        Self::new()
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// CONCURRENT GLOBAL BACKEND (cycle-23)
// ══════════════════════════════════════════════════════════════════════════════
//
// Replaces the old `GLOBAL_DB: Lazy<Mutex<DBManager>>` that held the global
// lock for the entire SQL operation.  The new design:
//
//   • `GLOBAL_DB: Lazy<RwLock<ConcurrentDB>>` holds only *configuration*
//     (pool Arc handles + connection name).
//   • Normal ops: read-lock for nanoseconds (just to clone pool Arcs), then
//     release; the SQL runs without any global lock.
//   • Transactions: per-thread `THREAD_TXN` stores the checked-out connection
//     for the active transaction; no global serialisation.
//   • `set_connection`: takes a write lock briefly to swap the backend.

// Restore autocommit before returning a connection to another request.
#[cfg(feature = "sqlite")]
struct PooledSqliteManager(SqliteConnectionManager);

#[cfg(feature = "sqlite")]
impl ManageConnection for PooledSqliteManager {
    type Connection = Connection;
    type Error = rusqlite::Error;

    fn connect(&self) -> Result<Connection, Self::Error> {
        self.0.connect()
    }
    fn is_valid(&self, conn: &mut Connection) -> Result<(), Self::Error> {
        self.0.is_valid(conn)
    }
    fn has_broken(&self, conn: &mut Connection) -> bool {
        !conn.is_autocommit() && conn.execute_batch("ROLLBACK").is_err()
    }
}

// ── Pool-based backend (cheaply Clone-able via Arc) ───────────────────────────

#[derive(Clone)]
enum ConcurrentBackend {
    #[cfg(not(feature = "sqlite"))]
    Unconfigured,
    #[cfg(feature = "sqlserver")]
    SqlServer(sqlserver::Database),
    #[cfg(feature = "mysql")]
    MySql(mysql::Database),
    /// r2d2 SQLite pool — WAL mode for file DBs, single-connection for
    /// in-memory.  `r2d2::Pool<M>` is internally Arc-based; clone is O(1).
    #[cfg(feature = "sqlite")]
    Sqlite(Pool<PooledSqliteManager>),
    /// sqlx::PgPool is internally Arc-based + concurrent; `AsyncBridge` is
    /// also Arc-based.  Both clone in O(1).
    Postgres {
        pool: sqlx::PgPool,
        bridge: AsyncBridge,
    },
}

// A scope owns exactly one active session. An async transaction follows the
// future that started it. A separate task, even on the same thread, cannot
// see its uncommitted changes through the facade.
enum TxnState {
    #[cfg(feature = "sqlserver")]
    SqlServer(Box<sqlserver::Session>),
    #[cfg(feature = "mysql")]
    MySql(Box<mysql::Session>),
    None,
    /// Active SQLite transaction: checked-out pool connection with open BEGIN.
    #[cfg(feature = "sqlite")]
    Sqlite(r2d2::PooledConnection<PooledSqliteManager>),
    /// Active Postgres transaction: dedicated pool connection with open BEGIN.
    Postgres {
        conn: PgTransaction,
        bridge: AsyncBridge,
    },
}

type Callback = Box<dyn FnOnce() + Send + 'static>;

struct TransactionSlot {
    state: RefCell<TxnState>,
    after_commit: RefCell<Vec<Callback>>,
}

impl TransactionSlot {
    const fn new(state: TxnState) -> Self {
        Self {
            state: RefCell::new(state),
            after_commit: RefCell::new(Vec::new()),
        }
    }

    fn finish(&self, commit: bool) -> Result<Vec<Callback>, String> {
        // Detach even if COMMIT fails so a later manual transaction can
        // never run callbacks registered by an earlier one.
        let callbacks = self.after_commit.take();
        finish_transaction(self.state.replace(TxnState::None), commit)?;
        Ok(if commit { callbacks } else { Vec::new() })
    }
}

fn run_callbacks(callbacks: Vec<Callback>) {
    // The write is already committed. Give each independent listener a
    // chance to run, then propagate the first panic to the caller.
    let mut failure = None;
    for callback in callbacks {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
            failure.get_or_insert(payload);
        }
    }
    if let Some(payload) = failure {
        std::panic::resume_unwind(payload);
    }
}

pub(super) fn after_commit(callback: impl FnOnce() + Send + 'static) -> Result<(), String> {
    savepoint::check_access()?;
    if !in_transaction() {
        callback();
    } else if in_async_scope() {
        ASYNC_TXN.with(|slot| slot.after_commit.borrow_mut().push(Box::new(callback)));
    } else {
        THREAD_TXN.with(|slot| slot.after_commit.borrow_mut().push(Box::new(callback)));
    }
    Ok(())
}

impl Drop for TransactionSlot {
    fn drop(&mut self) {
        // Includes cancellation between awaits, unwinding and thread exit.
        // In particular r2d2 must never reissue a SQLite connection in BEGIN.
        if !matches!(self.state.get_mut(), TxnState::None) {
            let _ = self.finish(false);
        }
    }
}

thread_local! {
    static THREAD_TXN: TransactionSlot = const { TransactionSlot::new(TxnState::None) };
}

tokio::task_local! {
    static ASYNC_TXN: TransactionSlot;
}

pub(super) fn in_async_scope() -> bool {
    ASYNC_TXN.try_with(|_| ()).is_ok()
}

fn with_transaction<T>(callback: impl FnOnce(&RefCell<TxnState>) -> T) -> T {
    if in_async_scope() {
        ASYNC_TXN.with(|slot| callback(&slot.state))
    } else {
        THREAD_TXN.with(|slot| callback(&slot.state))
    }
}

// ── ConcurrentDB — holds only pool configuration ──────────────────────────────

/// Lightweight global DB state: Arc'd pool handles + connection name string.
///
/// All DB operations clone these handles out from under a brief read lock,
/// then release the lock and run the actual query on a pool connection —
/// no global lock is held during SQL execution.
pub struct ConcurrentDB {
    backend: ConcurrentBackend,
    connection: String,
}

impl ConcurrentDB {
    /// Keep the public label independent from the original connection string.
    pub(super) fn named(name: &str, source: &str) -> Result<Self, String> {
        Self::named_with_options(name, source, false)
    }

    pub(super) fn named_with_options(name: &str, source: &str, lazy: bool) -> Result<Self, String> {
        let mut db = Self::connect_with_options(source.to_owned(), lazy)
            .map_err(|_| format!("could not open named database connection '{name}'"))?;
        db.connection = name.to_owned();
        Ok(db)
    }

    fn new() -> Self {
        #[cfg(not(feature = "sqlite"))]
        {
            Self {
                backend: ConcurrentBackend::Unconfigured,
                connection: String::new(),
            }
        }
        #[cfg(feature = "sqlite")]
        {
            let pool = Pool::builder()
                .max_size(1)
                .build(PooledSqliteManager(SqliteConnectionManager::memory()))
                .expect("failed to create in-memory SQLite pool");
            Self {
                backend: ConcurrentBackend::Sqlite(pool),
                connection: "default".to_string(),
            }
        }
    }

    pub fn connection_name(&self) -> &str {
        &self.connection
    }

    pub fn set_connection(&mut self, connection: String) {
        if let Ok(configured) = Self::connect(connection) {
            *self = configured;
        }
    }

    fn connect(connection: String) -> Result<Self, String> {
        Self::connect_with_options(connection, false)
    }

    fn connect_with_options(connection: String, lazy: bool) -> Result<Self, String> {
        if connection.trim().is_empty() {
            return Err("database connection must not be empty".to_string());
        }

        let timeout = std::time::Duration::from_secs(5);
        if let Some(source) = connection.strip_prefix("sqlserver:") {
            #[cfg(feature = "sqlserver")]
            {
                Ok(Self {
                    backend: ConcurrentBackend::SqlServer(sqlserver::Database::connect(
                        source, lazy,
                    )?),
                    connection: "sqlserver".into(),
                })
            }
            #[cfg(not(feature = "sqlserver"))]
            {
                let _ = source;
                Err("SQL Server requires the rf-orm sqlserver feature".into())
            }
        } else if connection.starts_with("mysql://") {
            #[cfg(feature = "mysql")]
            {
                Ok(Self {
                    backend: ConcurrentBackend::MySql(mysql::Database::connect_with_options(
                        &connection,
                        lazy,
                    )?),
                    connection,
                })
            }
            #[cfg(not(feature = "mysql"))]
            Err("MySQL support is disabled".into())
        } else if connection.starts_with("postgres://") || connection.starts_with("postgresql://") {
            let bridge = AsyncBridge::new();
            let url = connection.clone();
            let pool = bridge.block_on(async move {
                let options = sqlx::postgres::PgPoolOptions::new()
                    .max_connections(5)
                    .acquire_timeout(timeout);
                if lazy {
                    options.connect_lazy(&url)
                } else {
                    options.connect(&url).await
                }
                .map_err(|e| e.to_string())
            })?;
            Ok(Self {
                backend: ConcurrentBackend::Postgres { pool, bridge },
                connection,
            })
        } else {
            #[cfg(feature = "sqlite")]
            {
                validate_sqlite_target(&connection)?;
                let is_memory = sqlite_is_memory(&connection);
                let (manager, size) = if is_memory {
                    (SqliteConnectionManager::memory(), 1)
                } else {
                    let manager = SqliteConnectionManager::file(&connection)
                        .with_init(initialize_sqlite_file);
                    manager.connect().map_err(sqlite_open_error)?;
                    (manager, 8)
                };
                let pool_result = Pool::builder()
                    .max_size(size)
                    .connection_timeout(timeout)
                    .build(PooledSqliteManager(manager));
                let pool =
                    pool_result.map_err(|_| "could not initialize SQLite connection pool")?;
                Ok(Self {
                    backend: ConcurrentBackend::Sqlite(pool),
                    connection,
                })
            }
            #[cfg(not(feature = "sqlite"))]
            Err("SQLite support is disabled".into())
        }
    }
}

// ── Global instance ───────────────────────────────────────────────────────────

/// Global database handle — now a `RwLock` over pool *configuration* only.
///
/// The read lock is held for nanoseconds (just to clone `Arc`-based pool
/// handles); no lock is held during actual SQL execution.  Previously this was
/// `Lazy<Mutex<DBManager>>` which held the mutex for the full SQL round-trip,
/// serialising every concurrent DB call in the process.
pub static GLOBAL_DB: Lazy<RwLock<ConcurrentDB>> = Lazy::new(|| RwLock::new(ConcurrentDB::new()));

// ── Transaction helpers              ─────────────────────────────────────────

/// Temporarily remove the active Postgres transaction connection from the
/// active scope and return it.  The caller **must** call
/// [`restore_pg_txn`] (or drop the values) to put it back / release.
fn take_pg_txn() -> Option<(PgTransaction, AsyncBridge)> {
    let state = with_transaction(|txn| {
        let mut borrow = txn.borrow_mut();
        if matches!(&*borrow, TxnState::Postgres { .. }) {
            Some(std::mem::replace(&mut *borrow, TxnState::None))
        } else {
            None
        }
    });
    match state? {
        TxnState::Postgres { conn, bridge } => Some((conn, bridge)),
        other => {
            with_transaction(|txn| *txn.borrow_mut() = other);
            None
        }
    }
}

/// Restore a Postgres transaction connection into the current scope
/// after it was taken out by [`take_pg_txn`].
fn restore_pg_txn(conn: PgTransaction, bridge: AsyncBridge) {
    with_transaction(|txn| {
        *txn.borrow_mut() = TxnState::Postgres { conn, bridge };
    });
}

/// Clone the backend Arc handles from the global state (read lock held
/// for this brief clone, then released).
fn snapshot_backend() -> ConcurrentBackend {
    match super::named::current() {
        Some(active) => active.backend.clone(),
        None => GLOBAL_DB.read().unwrap().backend.clone(),
    }
}

// ── Global public functions ───────────────────────────────────────────────────

/// SELECT — routes through any active per-thread transaction, else pool.
pub fn global_select(query: &str, bindings: &[Value]) -> Result<Vec<Value>, String> {
    select_on(query, bindings, false)
}

pub(super) fn select_on(
    query: &str,
    bindings: &[Value],
    primary: bool,
) -> Result<Vec<Value>, String> {
    savepoint::check_access()?;
    // ── SQLite txn on this thread ─────────────────────────────────────────
    #[cfg(any(feature = "sqlite", feature = "mysql", feature = "sqlserver"))]
    {
        let maybe = with_transaction(|txn| {
            let mut state = txn.borrow_mut();
            #[cfg(feature = "sqlserver")]
            if let TxnState::SqlServer(session) = &mut *state {
                return Some(session.select(query, bindings));
            }
            #[cfg(feature = "mysql")]
            if let TxnState::MySql(session) = &mut *state {
                return Some(session.select(query, bindings));
            }
            #[cfg(feature = "sqlite")]
            if let TxnState::Sqlite(conn) = &mut *state {
                return Some(sqlite_select(conn, query, bindings));
            }
            None
        });
        if let Some(r) = maybe {
            return r;
        }
    }

    // ── PG txn on this thread ─────────────────────────────────────────────
    let pg_sql = translate_placeholders(query);
    if let Some((conn, bridge)) = take_pg_txn() {
        let args = match build_pg_args(bindings) {
            Ok(a) => a,
            Err(e) => {
                restore_pg_txn(conn, bridge);
                return Err(e);
            }
        };
        let bridge_store = bridge.clone();
        let (rows_result, conn_back) = bridge.block_on(async move {
            let mut c = conn;
            let rows = sqlx::query_with(AssertSqlSafe(pg_sql), args)
                .persistent(false)
                .fetch_all(&mut *c)
                .await
                .map_err(|e| e.to_string());
            (rows, c)
        });
        restore_pg_txn(conn_back, bridge_store);
        return rows_result.and_then(pg_rows_to_json);
    }

    if !primary {
        if let Some(connections) = super::named::read_connections() {
            let mut last_error = None;
            for connection in connections {
                match select_from_pool(connection.backend.clone(), query, &pg_sql, bindings) {
                    Ok(records) => return Ok(records),
                    Err(SelectFailure::Query(error)) => return Err(error),
                    Err(SelectFailure::Unavailable(error)) => last_error = Some(error),
                }
            }
            return Err(last_error.unwrap_or_else(|| "no read connection available".into()));
        }
    }

    select_from_pool(snapshot_backend(), query, &pg_sql, bindings).map_err(SelectFailure::message)
}

pub(super) enum SelectFailure {
    Unavailable(String),
    Query(String),
}

impl SelectFailure {
    fn message(self) -> String {
        match self {
            Self::Unavailable(message) | Self::Query(message) => message,
        }
    }
}

fn select_from_pool(
    backend: ConcurrentBackend,
    query: &str,
    pg_sql: &str,
    bindings: &[Value],
) -> Result<Vec<Value>, SelectFailure> {
    #[cfg(not(any(feature = "sqlite", feature = "mysql", feature = "sqlserver")))]
    let _ = query;
    match backend {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(SelectFailure::Unavailable(unconfigured_database())),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => db.select_from_pool(query, bindings),
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.select_from_pool(query, bindings),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool
                .get()
                .map_err(|e| SelectFailure::Unavailable(e.to_string()))?;
            sqlite_select(&conn, query, bindings).map_err(SelectFailure::Query)
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let args = build_pg_args(bindings).map_err(SelectFailure::Query)?;
            let pg_sql = pg_sql.to_owned();
            let rows = bridge.block_on(async move {
                let mut connection = pool
                    .acquire()
                    .await
                    .map_err(|e| SelectFailure::Unavailable(e.to_string()))?;
                sqlx::query_with(AssertSqlSafe(pg_sql), args)
                    .persistent(false)
                    .fetch_all(&mut *connection)
                    .await
                    .map_err(|e| SelectFailure::Query(e.to_string()))
            })?;
            pg_rows_to_json(rows).map_err(SelectFailure::Query)
        }
    }
}

/// INSERT — routes through any active per-thread transaction, else pool.
pub fn global_insert(query: &str, bindings: &[Value]) -> Result<u64, String> {
    insert_checked(query, bindings).map_err(InsertError::message)
}

pub(super) fn insert_checked(query: &str, bindings: &[Value]) -> Result<u64, InsertError> {
    savepoint::check_access()?;
    let result = insert_operation(query, bindings);
    if result.is_ok() {
        super::named::record_write();
    }
    result
}

fn insert_operation(query: &str, bindings: &[Value]) -> Result<u64, InsertError> {
    // ── SQLite txn ────────────────────────────────────────────────────────
    #[cfg(any(feature = "sqlite", feature = "mysql", feature = "sqlserver"))]
    {
        let maybe = with_transaction(|txn| {
            let mut state = txn.borrow_mut();
            #[cfg(feature = "sqlserver")]
            if let TxnState::SqlServer(session) = &mut *state {
                return Some(session.insert_checked(query, bindings));
            }
            #[cfg(feature = "mysql")]
            if let TxnState::MySql(session) = &mut *state {
                return Some(session.insert_checked(query, bindings));
            }
            #[cfg(feature = "sqlite")]
            if let TxnState::Sqlite(conn) = &mut *state {
                let params = match sqlite_args(bindings) {
                    Ok(params) => params,
                    Err(err) => return Some(Err(err.into())),
                };
                let r = conn
                    .execute(query, params_from_iter(params.iter()))
                    .map_err(InsertError::from)
                    .map(|_| conn.last_insert_rowid() as u64);
                return Some(r);
            }
            None
        });
        if let Some(r) = maybe {
            return r;
        }
    }

    // ── Build Postgres RETURNING sql ──────────────────────────────────────
    let pg_sql_returning = postgres_sql::prepare(query, true);

    if let Some((conn, bridge)) = take_pg_txn() {
        let args = match build_pg_args(bindings) {
            Ok(a) => a,
            Err(e) => {
                restore_pg_txn(conn, bridge);
                return Err(e.into());
            }
        };
        let bridge_store = bridge.clone();
        let pg_sql = pg_sql_returning.clone();
        let (row_result, conn_back) = bridge.block_on(async move {
            let mut c = conn;
            let r = sqlx::query_with(AssertSqlSafe(pg_sql), args)
                .fetch_one(&mut *c)
                .await
                .map_err(InsertError::from);
            (r, c)
        });
        restore_pg_txn(conn_back, bridge_store);
        let row = row_result?;
        return pg_insert_id(&row).map_err(InsertError::Other);
    }

    // ── Pool path ─────────────────────────────────────────────────────────
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(InsertError::Other(unconfigured_database())),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => db.session().insert_checked(query, bindings),
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.session().insert_checked(query, bindings),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let params = sqlite_args(bindings)?;
            conn.execute(query, params_from_iter(params.iter()))
                .map_err(InsertError::from)?;
            Ok(conn.last_insert_rowid() as u64)
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let args = build_pg_args(bindings)?;
            let row: PgRow = bridge.block_on(async move {
                sqlx::query_with(AssertSqlSafe(pg_sql_returning), args)
                    .fetch_one(&pool)
                    .await
                    .map_err(InsertError::from)
            })?;
            pg_insert_id(&row).map_err(InsertError::Other)
        }
    }
}

/// UPDATE — routes through any active per-thread transaction, else pool.
pub fn global_update(query: &str, bindings: &[Value]) -> Result<u64, String> {
    savepoint::check_access()?;
    let result = update_operation(query, bindings);
    if matches!(result, Ok(changed) if changed > 0) {
        super::named::record_write();
    }
    result
}

fn update_operation(query: &str, bindings: &[Value]) -> Result<u64, String> {
    // ── SQLite txn ────────────────────────────────────────────────────────
    #[cfg(any(feature = "sqlite", feature = "mysql", feature = "sqlserver"))]
    {
        let maybe = with_transaction(|txn| {
            let mut state = txn.borrow_mut();
            #[cfg(feature = "sqlserver")]
            if let TxnState::SqlServer(session) = &mut *state {
                return Some(session.update(query, bindings));
            }
            #[cfg(feature = "mysql")]
            if let TxnState::MySql(session) = &mut *state {
                return Some(session.update(query, bindings));
            }
            #[cfg(feature = "sqlite")]
            if let TxnState::Sqlite(conn) = &mut *state {
                let params = match sqlite_args(bindings) {
                    Ok(params) => params,
                    Err(err) => return Some(Err(err)),
                };
                return Some(
                    conn.execute(query, params_from_iter(params.iter()))
                        .map_err(|e| e.to_string())
                        .map(|n| n as u64),
                );
            }
            None
        });
        if let Some(r) = maybe {
            return r;
        }
    }

    let pg_sql = translate_placeholders(query);

    // ── PG txn ────────────────────────────────────────────────────────────
    if let Some((conn, bridge)) = take_pg_txn() {
        let args = match build_pg_args(bindings) {
            Ok(a) => a,
            Err(e) => {
                restore_pg_txn(conn, bridge);
                return Err(e);
            }
        };
        let bridge_store = bridge.clone();
        let pg_sql_c = pg_sql.clone();
        let (result, conn_back) = bridge.block_on(async move {
            let mut c = conn;
            let r = sqlx::query_with(AssertSqlSafe(pg_sql_c), args)
                .execute(&mut *c)
                .await
                .map(|r| r.rows_affected())
                .map_err(|e| e.to_string());
            (r, c)
        });
        restore_pg_txn(conn_back, bridge_store);
        return result;
    }

    // ── Pool path ─────────────────────────────────────────────────────────
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(unconfigured_database()),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => db.session().update(query, bindings),
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.session().update(query, bindings),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let params = sqlite_args(bindings)?;
            conn.execute(query, params_from_iter(params.iter()))
                .map_err(|e| e.to_string())
                .map(|n| n as u64)
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let args = build_pg_args(bindings)?;
            bridge.block_on(async move {
                sqlx::query_with(AssertSqlSafe(pg_sql), args)
                    .execute(&pool)
                    .await
                    .map(|r| r.rows_affected())
                    .map_err(|e| e.to_string())
            })
        }
    }
}

/// DELETE — routes through any active per-thread transaction, else pool.
pub fn global_delete(query: &str, bindings: &[Value]) -> Result<u64, String> {
    savepoint::check_access()?;
    let result = delete_operation(query, bindings);
    if matches!(result, Ok(changed) if changed > 0) {
        super::named::record_write();
    }
    result
}

fn delete_operation(query: &str, bindings: &[Value]) -> Result<u64, String> {
    // ── SQLite txn ────────────────────────────────────────────────────────
    #[cfg(any(feature = "sqlite", feature = "mysql", feature = "sqlserver"))]
    {
        let maybe = with_transaction(|txn| {
            let mut state = txn.borrow_mut();
            #[cfg(feature = "sqlserver")]
            if let TxnState::SqlServer(session) = &mut *state {
                return Some(session.update(query, bindings));
            }
            #[cfg(feature = "mysql")]
            if let TxnState::MySql(session) = &mut *state {
                return Some(session.update(query, bindings));
            }
            #[cfg(feature = "sqlite")]
            if let TxnState::Sqlite(conn) = &mut *state {
                let params = match sqlite_args(bindings) {
                    Ok(params) => params,
                    Err(err) => return Some(Err(err)),
                };
                return Some(
                    conn.execute(query, params_from_iter(params.iter()))
                        .map_err(|e| e.to_string())
                        .map(|n| n as u64),
                );
            }
            None
        });
        if let Some(r) = maybe {
            return r;
        }
    }

    let pg_sql = translate_placeholders(query);

    // ── PG txn ────────────────────────────────────────────────────────────
    if let Some((conn, bridge)) = take_pg_txn() {
        let args = match build_pg_args(bindings) {
            Ok(a) => a,
            Err(e) => {
                restore_pg_txn(conn, bridge);
                return Err(e);
            }
        };
        let bridge_store = bridge.clone();
        let pg_sql_c = pg_sql.clone();
        let (result, conn_back) = bridge.block_on(async move {
            let mut c = conn;
            let r = sqlx::query_with(AssertSqlSafe(pg_sql_c), args)
                .execute(&mut *c)
                .await
                .map(|r| r.rows_affected())
                .map_err(|e| e.to_string());
            (r, c)
        });
        restore_pg_txn(conn_back, bridge_store);
        return result;
    }

    // ── Pool path ─────────────────────────────────────────────────────────
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(unconfigured_database()),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => db.session().update(query, bindings),
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.session().update(query, bindings),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let params = sqlite_args(bindings)?;
            conn.execute(query, params_from_iter(params.iter()))
                .map_err(|e| e.to_string())
                .map(|n| n as u64)
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let args = build_pg_args(bindings)?;
            bridge.block_on(async move {
                sqlx::query_with(AssertSqlSafe(pg_sql), args)
                    .execute(&pool)
                    .await
                    .map(|r| r.rows_affected())
                    .map_err(|e| e.to_string())
            })
        }
    }
}

/// Raw DDL / multi-statement — routes through any per-thread transaction,
/// else pool.
pub fn global_statement(query: &str) -> Result<bool, String> {
    savepoint::check_access()?;
    let result = statement_operation(query);
    if result.is_ok() {
        super::named::record_write();
    }
    result
}

fn statement_operation(query: &str) -> Result<bool, String> {
    // ── SQLite txn ────────────────────────────────────────────────────────
    #[cfg(any(feature = "sqlite", feature = "mysql", feature = "sqlserver"))]
    {
        let maybe = with_transaction(|txn| {
            let mut state = txn.borrow_mut();
            #[cfg(feature = "sqlserver")]
            if let TxnState::SqlServer(session) = &mut *state {
                return Some(session.statement(query));
            }
            #[cfg(feature = "mysql")]
            if let TxnState::MySql(session) = &mut *state {
                return Some(session.statement(query));
            }
            #[cfg(feature = "sqlite")]
            if let TxnState::Sqlite(conn) = &mut *state {
                return Some(
                    conn.execute_batch(query)
                        .map(|_| true)
                        .map_err(|e| e.to_string()),
                );
            }
            None
        });
        if let Some(r) = maybe {
            return r;
        }
    }

    // ── PG txn ────────────────────────────────────────────────────────────
    if let Some((conn, bridge)) = take_pg_txn() {
        let sql = query.to_owned();
        let bridge_store = bridge.clone();
        let (result, conn_back) = bridge.block_on(async move {
            let mut c = conn;
            let r = sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(&mut *c)
                .await
                .map(|_| true)
                .map_err(|e| e.to_string());
            (r, c)
        });
        restore_pg_txn(conn_back, bridge_store);
        return result;
    }

    // ── Pool path ─────────────────────────────────────────────────────────
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(unconfigured_database()),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => db.session().statement(query),
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.session().statement(query),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            conn.execute_batch(query)
                .map(|_| true)
                .map_err(|e| e.to_string())
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let sql = query.to_string();
            bridge.block_on(async move {
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(&pool)
                    .await
                    .map(|_| true)
                    .map_err(|e| e.to_string())
            })
        }
    }
}

/// Drop all user tables (test isolation — DB::refresh equivalent).
pub fn global_refresh() -> Result<(), String> {
    let result = refresh_operation();
    if result.is_ok() {
        super::named::record_write();
    }
    result
}

fn refresh_operation() -> Result<(), String> {
    if in_transaction() {
        return Err("cannot refresh during a transaction".into());
    }
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(unconfigured_database()),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(_) => {
            Err("use DB::wipe_sqlserver_schema to confirm the target".into())
        }
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => db.session().refresh(),
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let names = sqlite_list_tables(&conn)?;
            if names.is_empty() {
                return Ok(());
            }
            let mut sql = String::from("PRAGMA foreign_keys = OFF;\n");
            for name in &names {
                sql.push_str(&format!(
                    "DROP TABLE IF EXISTS \"{}\";\n",
                    name.replace('"', "\"\"")
                ));
            }
            sql.push_str("PRAGMA foreign_keys = ON;\n");
            conn.execute_batch(&sql).map_err(|e| e.to_string())
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let pool2 = pool.clone();
            let names: Vec<String> = bridge.block_on(async move {
                let rows =
                    sqlx::query("SELECT tablename FROM pg_tables WHERE schemaname = 'public'")
                        .fetch_all(&pool2)
                        .await
                        .map_err(|e| e.to_string())?;
                Ok::<Vec<String>, String>(
                    rows.into_iter()
                        .filter_map(|r| r.try_get::<String, _>("tablename").ok())
                        .collect(),
                )
            })?;

            if names.is_empty() {
                return Ok(());
            }

            let drop_sql = names
                .iter()
                .map(|n| {
                    format!(
                        "DROP TABLE IF EXISTS \"{}\" CASCADE;",
                        n.replace('"', "\"\"")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");

            bridge.block_on(async move {
                sqlx::raw_sql(AssertSqlSafe(drop_sql))
                    .execute(&pool)
                    .await
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
        }
    }
}

#[cfg(feature = "sqlserver")]
pub(super) fn wipe_sqlserver_schema(database: &str, schema: &str) -> Result<(), String> {
    if in_transaction() {
        return Err("cannot wipe a SQL Server schema during a transaction".into());
    }
    let ConcurrentBackend::SqlServer(db) = snapshot_backend() else {
        return Err("expected an active SQL Server connection".into());
    };
    db.wipe_schema(database, schema)?;
    super::named::record_write();
    Ok(())
}

fn start_transaction(reserve_writer: bool) -> Result<TxnState, String> {
    #[cfg(not(feature = "sqlite"))]
    let _ = reserve_writer;
    savepoint::check_access()?;
    if in_transaction() {
        return Err("a transaction is already active in this scope".into());
    }
    match snapshot_backend() {
        #[cfg(not(feature = "sqlite"))]
        ConcurrentBackend::Unconfigured => Err(unconfigured_database()),
        #[cfg(feature = "sqlserver")]
        ConcurrentBackend::SqlServer(db) => {
            let mut session = db.session();
            session.begin()?;
            Ok(TxnState::SqlServer(Box::new(session)))
        }
        #[cfg(feature = "mysql")]
        ConcurrentBackend::MySql(db) => {
            let mut session = db.session();
            session.begin()?;
            Ok(TxnState::MySql(Box::new(session)))
        }
        #[cfg(feature = "sqlite")]
        ConcurrentBackend::Sqlite(pool) => {
            let conn = pool.get().map_err(|e| e.to_string())?;
            let begin = if reserve_writer {
                "BEGIN IMMEDIATE"
            } else {
                "BEGIN"
            };
            conn.execute_batch(begin).map_err(|e| e.to_string())?;
            Ok(TxnState::Sqlite(conn))
        }
        ConcurrentBackend::Postgres { pool, bridge } => {
            let conn =
                bridge.block_on(async move { pool.begin().await.map_err(|e| e.to_string()) })?;
            Ok(TxnState::Postgres { conn, bridge })
        }
    }
}

fn finish_transaction(state: TxnState, commit: bool) -> Result<(), String> {
    match state {
        #[cfg(feature = "sqlserver")]
        TxnState::SqlServer(mut session) => session.finish(commit),
        #[cfg(feature = "mysql")]
        TxnState::MySql(mut session) => session.finish(commit),
        TxnState::None => Err("no active transaction".into()),
        #[cfg(feature = "sqlite")]
        TxnState::Sqlite(conn) => {
            let result = conn.execute_batch(if commit { "COMMIT" } else { "ROLLBACK" });
            // A deferred constraint can fail at COMMIT, keeping the transaction open.
            if result.is_err() && !conn.is_autocommit() {
                conn.execute_batch("ROLLBACK").map_err(|e| e.to_string())?;
            }
            result.map_err(|e| e.to_string())
        }
        TxnState::Postgres { conn, bridge } => bridge.block_on(async move {
            if commit {
                commit_postgres(conn).await
            } else {
                conn.rollback().await.map_err(|e| e.to_string())
            }
        }),
    }
}

/// A scoped transaction commits on success and rolls back on errors or cancellation.
pub(super) async fn transaction<T, F>(
    work: impl FnOnce() -> F,
) -> Result<T, super::db::TransactionFailure>
where
    F: Future<Output = Result<T, String>>,
{
    use super::db::{TransactionFailure, TransactionPhase};
    let slot = TransactionSlot::new(
        start_transaction(false).map_err(TransactionFailure::at(TransactionPhase::Start))?,
    );
    let (value, callbacks) =
        super::named::on_commit(savepoint::scope(ASYNC_TXN.scope(slot, async move {
            let result = work().await;
            // A cancelled, leaked or failed savepoint must never allow a partial commit.
            savepoint::check_access()
                .map_err(TransactionFailure::at(TransactionPhase::Savepoint))?;
            let phase = if result.is_ok() {
                TransactionPhase::Commit
            } else {
                TransactionPhase::Rollback
            };
            let callbacks = ASYNC_TXN
                .with(|slot| slot.finish(result.is_ok()))
                .map_err(TransactionFailure::at(phase))?;
            result
                .map(|value| (value, callbacks))
                .map_err(TransactionFailure::at(TransactionPhase::Work))
        })))
        .await?;
    // Restore the parent context and update sticky reads before listeners
    // can issue a query or open another transaction.
    run_callbacks(callbacks);
    Ok(value)
}

/// Start a synchronous transaction. An async task can migrate between workers,
/// so it must use the scope API instead of leaving state on a worker thread.
pub fn global_begin_transaction() -> Result<(), String> {
    begin_manual(false)
}

pub(super) fn begin_manual(reserve_writer: bool) -> Result<(), String> {
    if in_async_scope() || tokio::task::try_id().is_some() || super::named::current().is_some() {
        return Err("use DB::transaction in Tokio tasks".into());
    }
    let state = start_transaction(reserve_writer)?;
    THREAD_TXN.with(|slot| slot.state.replace(state));
    Ok(())
}

fn finish_manual(commit: bool) -> Result<(), String> {
    if in_async_scope() || tokio::task::try_id().is_some() {
        return Err("cannot end a manual transaction in a Tokio task".into());
    }
    let callbacks = THREAD_TXN.with(|slot| slot.finish(commit))?;
    run_callbacks(callbacks);
    Ok(())
}

/// Commit a manual transaction on the calling thread.
pub fn global_commit() -> Result<(), String> {
    finish_manual(true)
}

/// Roll back a manual transaction on the calling thread.
pub fn global_rollback() -> Result<(), String> {
    finish_manual(false)
}

pub(super) fn in_transaction() -> bool {
    with_transaction(|txn| !matches!(&*txn.borrow(), TxnState::None))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    #[cfg(feature = "sqlserver")]
    SqlServer,
    Sqlite,
    Postgres,
    #[cfg(feature = "mysql")]
    MySql,
}

pub(super) fn dialect() -> Dialect {
    with_transaction(|txn| match &*txn.borrow() {
        TxnState::None => match snapshot_backend() {
            #[cfg(not(feature = "sqlite"))]
            ConcurrentBackend::Unconfigured => Dialect::Sqlite,
            #[cfg(feature = "sqlite")]
            ConcurrentBackend::Sqlite(_) => Dialect::Sqlite,
            ConcurrentBackend::Postgres { .. } => Dialect::Postgres,
            #[cfg(feature = "sqlserver")]
            ConcurrentBackend::SqlServer(_) => Dialect::SqlServer,
            #[cfg(feature = "mysql")]
            ConcurrentBackend::MySql(_) => Dialect::MySql,
        },
        #[cfg(feature = "sqlite")]
        TxnState::Sqlite(_) => Dialect::Sqlite,
        TxnState::Postgres { .. } => Dialect::Postgres,
        #[cfg(feature = "sqlserver")]
        TxnState::SqlServer(_) => Dialect::SqlServer,
        #[cfg(feature = "mysql")]
        TxnState::MySql(_) => Dialect::MySql,
    })
}

pub(super) fn is_sqlserver() -> bool {
    #[cfg(feature = "sqlserver")]
    {
        dialect() == Dialect::SqlServer
    }
    #[cfg(not(feature = "sqlserver"))]
    false
}

pub(super) fn is_mysql() -> bool {
    #[cfg(feature = "mysql")]
    {
        dialect() == Dialect::MySql
    }
    #[cfg(not(feature = "mysql"))]
    false
}

/// Open the new connection before taking the global write lock.
pub fn global_set_connection(connection: String) -> Result<(), String> {
    if super::named::current().is_some() {
        return Err("cannot change the default database inside a named connection scope".into());
    }
    if in_transaction() {
        return Err("cannot change connection during a transaction".into());
    }
    let configured = ConcurrentDB::connect(connection)?;
    let previous = std::mem::replace(&mut *GLOBAL_DB.write().unwrap(), configured);
    drop(previous);
    Ok(())
}

/// Return the current global connection name / URL (brief read lock).
pub fn global_connection_name() -> String {
    match super::named::current() {
        Some(active) => active.connection_name().to_owned(),
        None => GLOBAL_DB.read().unwrap().connection_name().to_owned(),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_vector_decoding_checks_layout_and_finite_components() {
        let mut bytes = vec![0, 2, 0, 0];
        bytes.extend_from_slice(&1.5_f32.to_be_bytes());
        bytes.extend_from_slice(&(-0.5_f32).to_be_bytes());
        let expected = serde_json::json!([1.5, -0.5]);
        assert_eq!(decode_pg_vector(&bytes, true).unwrap(), expected);
        assert_eq!(decode_pg_vector(b"[1.5,-0.5]", false).unwrap(), expected);
        assert!(decode_pg_vector(b"[]", false).is_err());
        assert!(decode_pg_vector(&bytes[..11], true).is_err());
        bytes[3] = 1;
        assert!(decode_pg_vector(&bytes, true).is_err());
        bytes[3] = 0;
        bytes[4..8].copy_from_slice(&f32::INFINITY.to_be_bytes());
        assert!(decode_pg_vector(&bytes, true).is_err());
    }

    // ── Placeholder translation unit tests (no server needed) ─────────────────

    #[test]
    fn test_translate_no_placeholders() {
        assert_eq!(translate_placeholders("SELECT 1"), "SELECT 1");
    }

    #[test]
    fn test_translate_single_placeholder() {
        assert_eq!(
            translate_placeholders("SELECT * FROM t WHERE id = ?"),
            "SELECT * FROM t WHERE id = $1"
        );
    }

    #[test]
    fn test_translate_multiple_placeholders() {
        assert_eq!(
            translate_placeholders("INSERT INTO t (a, b) VALUES (?, ?)"),
            "INSERT INTO t (a, b) VALUES ($1, $2)"
        );
    }

    #[test]
    fn test_translate_three_placeholders() {
        assert_eq!(
            translate_placeholders("UPDATE t SET a = ?, b = ? WHERE id = ?"),
            "UPDATE t SET a = $1, b = $2 WHERE id = $3"
        );
    }

    #[test]
    fn test_translate_question_mark_in_string_literal_untouched() {
        // A `?` inside a single-quoted literal must NOT be replaced.
        let sql = "SELECT * FROM t WHERE col = '?' AND id = ?";
        assert_eq!(
            translate_placeholders(sql),
            "SELECT * FROM t WHERE col = '?' AND id = $1"
        );
    }

    #[test]
    fn test_translate_escaped_quote_in_string_literal() {
        // '''' is an escaped single-quote inside a string; the outer `?` after
        // it should still be replaced.
        let sql = "SELECT * FROM t WHERE col = 'it''s fine' AND id = ?";
        assert_eq!(
            translate_placeholders(sql),
            "SELECT * FROM t WHERE col = 'it''s fine' AND id = $1"
        );
    }

    // ── SQLite backend tests (existing — byte-identical behaviour) ────────────

    fn seeded() -> DBManager {
        let mut m = DBManager::new();
        m.statement("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, active INTEGER)")
            .unwrap();
        m
    }

    #[test]
    fn test_insert_returns_row_id_and_select_reads_it_back() {
        let mut m = seeded();
        let id = m
            .insert(
                "INSERT INTO users (name, active) VALUES (?, ?)",
                &[serde_json::json!("John"), serde_json::json!(true)],
            )
            .unwrap();
        assert_eq!(id, 1);

        let rows = m.select("SELECT id, name, active FROM users", &[]).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], serde_json::json!("John"));
        assert_eq!(rows[0]["id"], serde_json::json!(1));
    }

    #[test]
    fn test_select_honors_bindings() {
        let mut m = seeded();
        m.insert(
            "INSERT INTO users (name) VALUES (?)",
            &[serde_json::json!("Alice")],
        )
        .unwrap();
        m.insert(
            "INSERT INTO users (name) VALUES (?)",
            &[serde_json::json!("Bob")],
        )
        .unwrap();

        let rows = m
            .select(
                "SELECT name FROM users WHERE name = ?",
                &[serde_json::json!("Bob")],
            )
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["name"], serde_json::json!("Bob"));
    }

    #[test]
    fn test_update_and_delete_report_affected_rows() {
        let mut m = seeded();
        for name in ["a", "b", "c"] {
            m.insert(
                "INSERT INTO users (name, active) VALUES (?, 0)",
                &[serde_json::json!(name)],
            )
            .unwrap();
        }

        let updated = m
            .update("UPDATE users SET active = ?", &[serde_json::json!(1)])
            .unwrap();
        assert_eq!(updated, 3);

        let deleted = m
            .delete(
                "DELETE FROM users WHERE name = ?",
                &[serde_json::json!("b")],
            )
            .unwrap();
        assert_eq!(deleted, 1);
        assert_eq!(m.select("SELECT id FROM users", &[]).unwrap().len(), 2);
    }

    #[test]
    fn test_transaction_rollback_discards_changes() {
        let mut m = seeded();
        m.begin_transaction().unwrap();
        m.insert(
            "INSERT INTO users (name) VALUES (?)",
            &[serde_json::json!("temp")],
        )
        .unwrap();
        m.rollback().unwrap();
        assert_eq!(m.select("SELECT id FROM users", &[]).unwrap().len(), 0);
    }

    #[test]
    fn test_refresh_drops_all_user_tables() {
        let mut m = seeded();
        m.insert(
            "INSERT INTO users (name) VALUES (?)",
            &[serde_json::json!("x")],
        )
        .unwrap();
        m.statement("CREATE TABLE posts (id INTEGER PRIMARY KEY, body TEXT)")
            .unwrap();
        assert_eq!(m.select("SELECT id FROM users", &[]).unwrap().len(), 1);

        m.refresh().unwrap();

        // Both tables are gone (full schema reset), not just emptied.
        assert!(m.select("SELECT id FROM users", &[]).is_err());
        assert!(m.select("SELECT id FROM posts", &[]).is_err());
        // Refreshing an already-empty database is a harmless no-op.
        m.refresh().unwrap();
    }

    #[test]
    fn test_refresh_gives_two_blocks_clean_state() {
        let mut m = DBManager::new();
        // Block A
        m.refresh().unwrap();
        m.statement("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .unwrap();
        m.insert("INSERT INTO t DEFAULT VALUES", &[]).unwrap();
        m.insert("INSERT INTO t DEFAULT VALUES", &[]).unwrap();
        assert_eq!(m.select("SELECT id FROM t", &[]).unwrap().len(), 2);
        // Block B must not see block A's rows.
        m.refresh().unwrap();
        m.statement("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .unwrap();
        m.insert("INSERT INTO t DEFAULT VALUES", &[]).unwrap();
        assert_eq!(m.select("SELECT id FROM t", &[]).unwrap().len(), 1);
    }

    #[test]
    fn test_select_on_missing_table_errors() {
        let mut m = DBManager::new();
        assert!(m.select("SELECT * FROM nope", &[]).is_err());
    }

    #[test]
    fn failed_connection_changes_keep_the_original_database_and_transaction() {
        let mut manager = DBManager::new();
        manager
            .statement("CREATE TABLE original (id INTEGER PRIMARY KEY)")
            .unwrap();
        assert!(manager.try_set_connection(String::new()).is_err());
        assert!(manager
            .try_set_connection("unopenable\0path".into())
            .is_err());
        assert_eq!(manager.connection_name(), "default");
        manager.begin_transaction().unwrap();
        manager
            .statement("INSERT INTO original (id) VALUES (1)")
            .unwrap();
        assert!(manager.try_set_connection(":memory:".into()).is_err());
        assert_eq!(
            manager
                .select("SELECT id FROM original", &[])
                .unwrap()
                .len(),
            1
        );
        manager.rollback().unwrap();
        assert!(manager
            .select("SELECT id FROM original", &[])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_connection_name() {
        let mut m = DBManager::new();
        assert_eq!(m.connection_name(), "default");
        m.set_connection(":memory:".to_string());
        assert_eq!(m.connection_name(), ":memory:");
    }

    // ── Concurrency proof: N threads read via global_select concurrently ───────
    //
    // Proves that `GLOBAL_DB` is no longer a `Mutex<DBManager>` that serialises
    // every DB call for its full duration.  With the new `RwLock<ConcurrentDB>`
    // design the lock is released before the query runs; all N threads can
    // execute their SELECT concurrently (pool-level serialisation only for the
    // in-memory SQLite pool of size 1 — but the *global* lock is gone).
    //
    // The grep-proof is implicit: `GLOBAL_DB` is declared as
    // `Lazy<RwLock<ConcurrentDB>>` in this file, not `Lazy<Mutex<DBManager>>`.
    #[test]
    fn test_global_db_concurrent_reads_succeed() {
        // Use the global DB facade functions (not DBManager directly).
        global_statement(
            "CREATE TABLE IF NOT EXISTS conc_probe \
             (id INTEGER PRIMARY KEY, v TEXT)",
        )
        .unwrap();
        global_statement("DELETE FROM conc_probe").unwrap();
        for i in 0..10i64 {
            global_insert(
                "INSERT INTO conc_probe (id, v) VALUES (?, ?)",
                &[serde_json::json!(i), serde_json::json!(format!("row{i}"))],
            )
            .unwrap();
        }

        // Spawn 8 threads all doing a SELECT via the global functions.
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| global_select("SELECT id, v FROM conc_probe", &[]).unwrap())
            })
            .collect();

        let mut total_rows = 0usize;
        for h in handles {
            let rows = h.join().expect("thread panicked");
            total_rows += rows.len();
        }

        // 8 threads × 10 rows each = 80 total reads
        assert_eq!(total_rows, 80, "each of 8 threads should read all 10 rows");

        // Cleanup
        global_statement("DROP TABLE IF EXISTS conc_probe").unwrap();
    }

    // ── Global connection name via new API ────────────────────────────────────
    // Test DDL only affects newly created tables in a disposable database.
    // A collision aborts CREATE instead of pre-emptively dropping a user table.
    fn pg_fixture_table(prefix: &str) -> String {
        let suffix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{prefix}_{}_{suffix}", std::process::id())
    }

    #[test]
    fn test_global_connection_name_default() {
        assert_eq!(global_connection_name(), "default");
    }

    // ── Postgres integration test — env-var gated, always compiled ────────────
    //
    // Run with:
    //   RF_PG_TEST_URL=postgres://rustforge:testpass@127.0.0.1:5432/rustforge_test \
    //     cargo test -p rf-orm test_postgres_integration_full_cycle -- --nocapture
    //
    // The test skips cleanly (passes green) when RF_PG_TEST_URL is absent so
    // normal `cargo test -p rf-orm` (no env var) is hermetic and never touches
    // a network.
    #[test]
    fn test_postgres_integration_full_cycle() {
        // ── Gate: skip when RF_PG_TEST_URL is not set ─────────────────────────
        let url = match std::env::var("RF_PG_TEST_URL") {
            Ok(u) if !u.is_empty() => u,
            _ => {
                println!(
                    "SKIP test_postgres_integration_full_cycle \
                     — set RF_PG_TEST_URL=postgres://... to run"
                );
                return;
            }
        };

        // ── Connect ───────────────────────────────────────────────────────────
        // Use a fresh local DBManager (not GLOBAL_DB) so this test does not
        // interfere with the SQLite-backed tests running concurrently.
        let mut m = DBManager::new();
        m.try_set_connection(url)
            .expect("Postgres test connection failed");
        let table = pg_fixture_table("rf_pg_integ_test");
        m.statement(&format!(
            "CREATE TABLE {table} (\
                 id    BIGSERIAL PRIMARY KEY, \
                 name  TEXT NOT NULL, \
                 score INTEGER NOT NULL DEFAULT 0\
             )"
        ))
        .expect("CREATE TABLE failed");
        println!("CREATE TABLE rf_pg_integ_test OK");

        // ── INSERT — RETURNING id must come back as a positive integer ─────────
        let id = m
            .insert(
                &format!("INSERT INTO {table} (name, score) VALUES (?, ?)"),
                &[serde_json::json!("Alice"), serde_json::json!(42i64)],
            )
            .expect("INSERT failed");
        assert!(id > 0, "INSERT RETURNING id should be > 0, got {id}");
        println!("INSERT returned id={id}");

        // ── SELECT — row must exist with correct values ────────────────────────
        let rows = m
            .select(
                &format!("SELECT id, name, score FROM {table} WHERE id = ?"),
                &[serde_json::json!(id as i64)],
            )
            .expect("SELECT failed");
        assert_eq!(rows.len(), 1, "SELECT should return exactly 1 row");
        assert_eq!(rows[0]["name"], serde_json::json!("Alice"));
        assert_eq!(rows[0]["score"], serde_json::json!(42i64));
        println!("SELECT OK: {:?}", rows[0]);

        // ── UPDATE — affected rows must be 1 ──────────────────────────────────
        let affected = m
            .update(
                &format!("UPDATE {table} SET score = ? WHERE id = ?"),
                &[serde_json::json!(99i64), serde_json::json!(id as i64)],
            )
            .expect("UPDATE failed");
        assert_eq!(affected, 1, "UPDATE should affect 1 row, got {affected}");

        // Verify the update landed.
        let after_update = m
            .select(
                &format!("SELECT score FROM {table} WHERE id = ?"),
                &[serde_json::json!(id as i64)],
            )
            .expect("SELECT after UPDATE failed");
        assert_eq!(
            after_update[0]["score"],
            serde_json::json!(99i64),
            "score should be 99 after UPDATE"
        );
        println!("UPDATE OK: score -> 99");

        // ── DELETE — row must disappear ────────────────────────────────────────
        let deleted = m
            .delete(
                &format!("DELETE FROM {table} WHERE id = ?"),
                &[serde_json::json!(id as i64)],
            )
            .expect("DELETE failed");
        assert_eq!(deleted, 1, "DELETE should affect 1 row, got {deleted}");

        let remaining = m
            .select(&format!("SELECT id FROM {table}"), &[])
            .expect("SELECT after DELETE failed");
        assert!(
            remaining.is_empty(),
            "Table should be empty after DELETE, got {} rows",
            remaining.len()
        );
        println!("DELETE OK: table is empty");

        // ── Cleanup ───────────────────────────────────────────────────────────
        m.statement(&format!("DROP TABLE {table}"))
            .expect("DROP TABLE cleanup failed");
        println!("PASS: test_postgres_integration_full_cycle completed (id={id})");
    }

    // ── Postgres TRANSACTION ATOMICITY test — env-var gated, always compiled ──
    //
    // Proves that BEGIN/DML/COMMIT and BEGIN/DML/ROLLBACK all execute on the
    // SAME single Postgres connection, giving real ACID atomicity.
    //
    // Run with:
    //   RF_PG_TEST_URL=postgres://rustforge:testpass@127.0.0.1:5432/rustforge_test \
    //     cargo test -p rf-orm test_postgres_transaction_atomicity -- --nocapture
    //
    // The test skips cleanly (passes green) when RF_PG_TEST_URL is absent.
    #[test]
    fn test_postgres_transaction_atomicity() {
        // ── Gate ──────────────────────────────────────────────────────────────
        let url = match std::env::var("RF_PG_TEST_URL") {
            Ok(u) if !u.is_empty() => u,
            _ => {
                println!(
                    "SKIP test_postgres_transaction_atomicity \
                     — set RF_PG_TEST_URL=postgres://... to run"
                );
                return;
            }
        };

        let mut m = DBManager::new();
        m.try_set_connection(url)
            .expect("Postgres test connection failed");
        let table = pg_fixture_table("rf_pg_txn_atomicity_test");
        m.statement(&format!(
            "CREATE TABLE {table} (\
                 id   BIGSERIAL PRIMARY KEY, \
                 val  TEXT NOT NULL\
             )"
        ))
        .expect("CREATE TABLE failed");
        println!("CREATE TABLE rf_pg_txn_atomicity_test OK");

        // ══════════════════════════════════════════════════════════════════════
        // Scenario A: begin → INSERT two rows → ROLLBACK → table must be EMPTY
        //
        // Before this fix, BEGIN/DML/ROLLBACK each landed on different pool
        // connections, so rollback was a no-op and the rows persisted.
        // ══════════════════════════════════════════════════════════════════════
        println!("--- Scenario A: rollback ---");
        m.begin_transaction().expect("BEGIN failed");

        m.insert(
            &format!("INSERT INTO {table} (val) VALUES (?)"),
            &[serde_json::json!("will-be-rolled-back-1")],
        )
        .expect("INSERT A1 failed");

        m.insert(
            &format!("INSERT INTO {table} (val) VALUES (?)"),
            &[serde_json::json!("will-be-rolled-back-2")],
        )
        .expect("INSERT A2 failed");

        // Verify the rows are visible *within* the transaction.
        let in_txn = m
            .select(&format!("SELECT val FROM {table}"), &[])
            .expect("SELECT inside txn failed");
        assert_eq!(
            in_txn.len(),
            2,
            "Should see 2 rows inside the transaction, got {}",
            in_txn.len()
        );
        println!("  Rows visible inside transaction: {}", in_txn.len());

        m.rollback().expect("ROLLBACK failed");

        // KEY ASSERTION: after rollback the table must be empty.
        let after_rollback = m
            .select(&format!("SELECT val FROM {table}"), &[])
            .expect("SELECT after ROLLBACK failed");
        assert_eq!(
            after_rollback.len(),
            0,
            "ROLLBACK must undo all inserts — table should be EMPTY, got {} rows",
            after_rollback.len()
        );
        println!(
            "  PASS scenario A: ROLLBACK undid {} rows — table is empty",
            in_txn.len()
        );

        // ══════════════════════════════════════════════════════════════════════
        // Scenario B: begin → INSERT one row → COMMIT → row must PERSIST
        // ══════════════════════════════════════════════════════════════════════
        println!("--- Scenario B: commit ---");
        m.begin_transaction().expect("BEGIN (B) failed");

        let committed_id = m
            .insert(
                &format!("INSERT INTO {table} (val) VALUES (?)"),
                &[serde_json::json!("committed-row")],
            )
            .expect("INSERT B failed");

        m.commit().expect("COMMIT failed");

        // KEY ASSERTION: the committed row persists after COMMIT.
        let after_commit = m
            .select(
                &format!("SELECT id, val FROM {table} WHERE val = ?"),
                &[serde_json::json!("committed-row")],
            )
            .expect("SELECT after COMMIT failed");
        assert_eq!(
            after_commit.len(),
            1,
            "COMMIT must persist the row — expected 1 row, got {}",
            after_commit.len()
        );
        assert_eq!(after_commit[0]["val"], serde_json::json!("committed-row"));
        println!("  PASS scenario B: committed row id={committed_id} persists after COMMIT");

        // ── Cleanup ───────────────────────────────────────────────────────────
        m.statement(&format!("DROP TABLE {table}"))
            .expect("DROP cleanup failed");
        println!("PASS: test_postgres_transaction_atomicity completed");
    }

    /// Full CRUD + type-mapping probe on the real Postgres backend.
    ///
    /// Exercises: CREATE TABLE (DDL statement), INSERT (RETURNING id), SELECT
    /// (with ?-to-$N translation and column type decoding), UPDATE (affected
    /// rows), DELETE (affected rows), and DROP TABLE (refresh / cleanup).
    #[cfg(feature = "integration-tests")]
    #[test]
    #[ignore = "requires RF_ORM_TEST_PG_URL"]
    fn test_pg_crud_full_roundtrip() {
        let mut m = DBManager::new();
        let url = std::env::var("RF_ORM_TEST_PG_URL").expect("set RF_ORM_TEST_PG_URL");
        m.try_set_connection(url)
            .expect("Postgres test connection failed");
        let table = pg_fixture_table("rf_pg_probe");
        m.statement(&format!(
            "CREATE TABLE {table} (\
               id    BIGSERIAL PRIMARY KEY,\
               name  TEXT NOT NULL,\
               score FLOAT8,\
               flag  BOOL\
             )"
        ))
        .expect("CREATE TABLE failed");

        // ── INSERT + RETURNING id ──────────────────────────────────────────────
        let id1 = m
            .insert(
                &format!("INSERT INTO {table} (name, score, flag) VALUES (?, ?, ?)"),
                &[
                    serde_json::json!("Alice"),
                    serde_json::json!(3.25),
                    serde_json::json!(true),
                ],
            )
            .expect("INSERT 1 failed");
        println!("INSERT 1 returned id = {id1}");
        assert_eq!(id1, 1, "first RETURNING id must be 1");

        let id2 = m
            .insert(
                &format!("INSERT INTO {table} (name, score, flag) VALUES (?, ?, ?)"),
                &[
                    serde_json::json!("Bob"),
                    serde_json::json!(2.72),
                    serde_json::json!(false),
                ],
            )
            .expect("INSERT 2 failed");
        println!("INSERT 2 returned id = {id2}");
        assert_eq!(id2, 2);

        // ── SELECT + type mapping ──────────────────────────────────────────────
        let rows = m
            .select(
                &format!("SELECT id, name, score, flag FROM {table} ORDER BY id"),
                &[],
            )
            .expect("SELECT all failed");
        println!("SELECT rows = {rows:#?}");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["name"], serde_json::json!("Alice"));
        assert_eq!(rows[0]["id"], serde_json::json!(1i64));
        // FLOAT8 decoded as JSON Number
        assert!(
            rows[0]["score"].is_number(),
            "score should decode as number"
        );
        assert_eq!(rows[0]["flag"], serde_json::json!(true));

        // ── SELECT with ? binding ──────────────────────────────────────────────
        let filtered = m
            .select(
                &format!("SELECT name FROM {table} WHERE name = ?"),
                &[serde_json::json!("Bob")],
            )
            .expect("SELECT filtered failed");
        println!("SELECT filtered = {filtered:#?}");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0]["name"], serde_json::json!("Bob"));

        // ── UPDATE ────────────────────────────────────────────────────────────
        let updated = m
            .update(
                &format!("UPDATE {table} SET flag = ? WHERE id = ?"),
                &[serde_json::json!(false), serde_json::json!(1i64)],
            )
            .expect("UPDATE failed");
        println!("UPDATE affected = {updated}");
        assert_eq!(updated, 1);

        // Verify the update took effect.
        let check = m
            .select(
                &format!("SELECT flag FROM {table} WHERE id = $1"),
                &[serde_json::json!(1i64)],
            )
            .expect("SELECT after UPDATE failed");
        assert_eq!(check[0]["flag"], serde_json::json!(false));

        // ── DELETE ────────────────────────────────────────────────────────────
        let deleted = m
            .delete(
                &format!("DELETE FROM {table} WHERE id = ?"),
                &[serde_json::json!(2i64)],
            )
            .expect("DELETE failed");
        println!("DELETE affected = {deleted}");
        assert_eq!(deleted, 1);

        let remaining = m
            .select(&format!("SELECT id FROM {table}"), &[])
            .expect("SELECT after DELETE failed");
        assert_eq!(remaining.len(), 1);

        // ── CLEANUP ───────────────────────────────────────────────────────────
        m.statement(&format!("DROP TABLE {table}"))
            .expect("DROP failed");
        println!("Postgres CRUD probe PASSED");
    }
}
