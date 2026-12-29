//! SQLx implementation behind the synchronous MySQL facade.
//! Transactions own their pooled connection, including across bridge calls.
use super::db_manager::{InsertError, SelectFailure};
use rf_async_bridge::AsyncBridge;
use serde_json::{Map, Value};
use sqlx::mysql::{types::MySqlTime, MySqlArguments, MySqlPoolOptions, MySqlQueryResult, MySqlRow};
use sqlx::{
    Arguments, AssertSqlSafe, Column, MySql, MySqlConnection, MySqlPool, Row, Transaction,
    TypeInfo, ValueRef,
};
use std::{future::Future, pin::Pin, time::Duration};
use time::{Date, OffsetDateTime, PrimitiveDateTime};

type Operation<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

#[derive(Clone)]
pub(super) struct Database {
    pool: MySqlPool,
    bridge: AsyncBridge,
}

pub(super) struct Session {
    database: Database,
    transaction: Option<Transaction<'static, MySql>>,
}

impl Database {
    pub(super) fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_options(url, false)
    }

    pub(super) fn connect_with_options(url: &str, lazy: bool) -> Result<Self, String> {
        let bridge = AsyncBridge::new();
        let url = url.to_owned();
        let pool = bridge.block_on(async move {
            let options = MySqlPoolOptions::new()
                .max_connections(5)
                .acquire_timeout(Duration::from_secs(5));
            if lazy {
                options.connect_lazy(&url)
            } else {
                options.connect(&url).await
            }
            .map_err(|_| "Could not connect to MySQL".to_owned())
        })?;
        Ok(Self { pool, bridge })
    }

    pub(super) fn session(&self) -> Session {
        Session {
            database: self.clone(),
            transaction: None,
        }
    }

    pub(super) fn select_from_pool(
        &self,
        query: &str,
        bindings: &[Value],
    ) -> Result<Vec<Value>, SelectFailure> {
        let sql = query.to_owned();
        let args = arguments(bindings).map_err(SelectFailure::Query)?;
        let pool = self.pool.clone();
        self.bridge.block_on(async move {
            let mut connection = pool
                .acquire()
                .await
                .map_err(|error| SelectFailure::Unavailable(db_error(error)))?;
            select_on_connection(&mut connection, sql, args)
                .await
                .map_err(SelectFailure::Query)
        })
    }

    // Like the other backends this is a destructive, explicitly requested
    // reset of the current schema. Never put a connection with relaxed foreign
    // key checks back into the pool, even when a DROP fails.
    pub(super) fn refresh(&self) -> Result<(), String> {
        let pool = self.pool.clone();
        self.bridge.block_on(async move {
            let mut connection = pool.acquire().await.map_err(db_error)?;
            connection.close_on_drop();
            let tables: Vec<String> = sqlx::query_scalar(
                "SELECT TABLE_NAME FROM information_schema.TABLES
                 WHERE TABLE_SCHEMA=DATABASE() AND TABLE_TYPE='BASE TABLE'",
            )
            .fetch_all(&mut *connection)
            .await
            .map_err(db_error)?;
            if !tables.is_empty() {
                sqlx::query("SET FOREIGN_KEY_CHECKS=0")
                    .execute(&mut *connection)
                    .await
                    .map_err(db_error)?;
                for table in tables {
                    let sql = format!("DROP TABLE IF EXISTS `{}`", table.replace('`', "``"));
                    sqlx::query(AssertSqlSafe(sql))
                        .execute(&mut *connection)
                        .await
                        .map_err(db_error)?;
                }
            }
            Ok(())
        })
    }
}

async fn select_on_connection(
    connection: &mut MySqlConnection,
    sql: String,
    args: MySqlArguments,
) -> Result<Vec<Value>, String> {
    let rows = sqlx::query_with(AssertSqlSafe(sql), args)
        .fetch_all(connection)
        .await
        .map_err(db_error)?;
    rows.iter().map(row_to_json).collect()
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.active() {
            // Finish before the session's bridge can stop driving SQLx.
            let _ = self.finish(false);
        }
    }
}

impl Session {
    pub(super) fn active(&self) -> bool {
        self.transaction.is_some()
    }

    pub(super) fn begin(&mut self) -> Result<(), String> {
        if self.active() {
            return Err("transaction already active".into());
        }
        let pool = self.database.pool.clone();
        self.transaction = Some(self.database.bridge.block_on(async move {
            let mut tx = pool.begin().await.map_err(db_error)?;
            // A server-side rollback (e.g. a victim of a deadlock) or an
            // implicit commit removes this marker. A bare COMMIT afterwards
            // would report success for a transaction that no longer exists.
            sqlx::raw_sql("SAVEPOINT rf_outer_transaction")
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            Ok::<_, String>(tx)
        })?);
        Ok(())
    }

    pub(super) fn finish(&mut self, commit: bool) -> Result<(), String> {
        let mut tx = self.transaction.take().ok_or("no active transaction")?;
        self.database.bridge.block_on(async move {
            if commit {
                if let Err(error) = sqlx::raw_sql("RELEASE SAVEPOINT rf_outer_transaction")
                    .execute(&mut *tx)
                    .await
                {
                    let _ = tx.rollback().await;
                    return Err(db_error(error));
                }
                tx.commit().await
            } else {
                tx.rollback().await
            }
            .map_err(db_error)
        })
    }

    pub(super) fn refresh(&self) -> Result<(), String> {
        if self.active() {
            return Err("cannot refresh during a transaction".into());
        }
        self.database.refresh()
    }

    fn run<T: Send + 'static>(
        &mut self,
        operation: impl for<'a> FnOnce(&'a mut MySqlConnection) -> Operation<'a, T> + Send + 'static,
    ) -> Result<T, String> {
        if let Some(mut tx) = self.transaction.take() {
            let (result, tx) = self.database.bridge.block_on(async move {
                let result = operation(&mut tx).await;
                (result, tx)
            });
            // Keep even a failed transaction attached until commit/rollback.
            self.transaction = Some(tx);
            result
        } else {
            let pool = self.database.pool.clone();
            self.database.bridge.block_on(async move {
                let mut conn = pool.acquire().await.map_err(db_error)?;
                operation(&mut conn).await
            })
        }
    }

    pub(super) fn select(&mut self, query: &str, bindings: &[Value]) -> Result<Vec<Value>, String> {
        let sql = query.to_owned();
        let args = arguments(bindings)?;
        self.run(move |conn| Box::pin(select_on_connection(conn, sql, args)))
    }

    fn execute(
        &mut self,
        query: &str,
        bindings: &[Value],
    ) -> Result<MySqlQueryResult, InsertError> {
        let sql = query.to_owned();
        let args = arguments(bindings)?;
        self.run(move |conn| {
            Box::pin(async move {
                Ok(sqlx::query_with(AssertSqlSafe(sql), args)
                    .execute(conn)
                    .await)
            })
        })?
        .map_err(|error| InsertError::sqlx(error, db_error))
    }

    pub(super) fn insert(&mut self, query: &str, bindings: &[Value]) -> Result<u64, String> {
        self.insert_checked(query, bindings)
            .map_err(InsertError::message)
    }

    pub(super) fn insert_checked(
        &mut self,
        query: &str,
        bindings: &[Value],
    ) -> Result<u64, InsertError> {
        self.execute(query, bindings)
            .map(|result| result.last_insert_id())
    }

    pub(super) fn update(&mut self, query: &str, bindings: &[Value]) -> Result<u64, String> {
        self.execute(query, bindings)
            .map(|result| result.rows_affected())
            .map_err(InsertError::message)
    }

    // MySQL rejects SAVEPOINT / ROLLBACK TO / RELEASE in the prepared
    // statement protocol (ER_UNSUPPORTED_PS). Only the framework's generated
    // transaction controls go through this path. Application DML stays bound.
    pub(super) fn savepoint_statement(&mut self, sql: String) -> Result<(), String> {
        self.run(move |conn| {
            Box::pin(async move {
                sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(conn)
                    .await
                    .map(|_| ())
                    .map_err(db_error)
            })
        })
    }

    pub(super) fn statement(&mut self, query: &str) -> Result<bool, String> {
        self.execute(query, &[])
            .map(|_| true)
            .map_err(InsertError::message)
    }
}

// MySQL errors often contain field values or the entire original statement.
// Preserve the diagnostic code but keep potentially sensitive data out.
fn db_error(error: sqlx::Error) -> String {
    if let Some(mysql) = error
        .as_database_error()
        .and_then(|e| e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
    {
        return format!(
            "MySQL query failed (error {}, SQLSTATE {})",
            mysql.number(),
            mysql.code().unwrap_or("unknown")
        );
    }
    error
        .as_database_error()
        .and_then(|e| e.code())
        .map(|code| format!("MySQL query failed (SQLSTATE {code})"))
        .unwrap_or_else(|| "MySQL operation failed".into())
}

fn arguments(values: &[Value]) -> Result<MySqlArguments, String> {
    let mut args = MySqlArguments::default();
    for value in values {
        match value {
            Value::Null => args.add(Option::<String>::None),
            Value::Bool(v) => args.add(*v),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    args.add(i)
                } else if let Some(u) = n.as_u64() {
                    args.add(u)
                } else {
                    args.add(n.as_f64().ok_or("invalid MySQL number")?)
                }
            }
            Value::String(s) => args.add(s.clone()),
            Value::Array(_) | Value::Object(_) => args.add(value.to_string()),
        }
        .map_err(|_| "cannot bind MySQL value")?;
    }
    Ok(args)
}

fn row_to_json(row: &MySqlRow) -> Result<Value, String> {
    let mut result = Map::with_capacity(row.len());
    for (i, column) in row.columns().iter().enumerate() {
        let decode_error = |_| {
            format!(
                "Could not decode MySQL column {i} ({})",
                column.type_info().name()
            )
        };
        let value = if row.try_get_raw(i).map_err(decode_error)?.is_null() {
            Value::Null
        } else {
            match column.type_info().name() {
                "BOOLEAN" => Value::Bool(row.try_get(i).map_err(decode_error)?),
                "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
                    Value::from(row.try_get::<i64, _>(i).map_err(decode_error)?)
                }
                "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED"
                | "INT UNSIGNED" | "BIGINT UNSIGNED" | "BIT" | "YEAR" => {
                    Value::from(row.try_get::<u64, _>(i).map_err(decode_error)?)
                }
                "FLOAT" => Value::from(row.try_get::<f32, _>(i).map_err(decode_error)?),
                "DOUBLE" => Value::from(row.try_get::<f64, _>(i).map_err(decode_error)?),
                "DATE" => {
                    Value::String(row.try_get::<Date, _>(i).map_err(decode_error)?.to_string())
                }
                "TIME" => Value::String(
                    row.try_get::<MySqlTime, _>(i)
                        .map_err(decode_error)?
                        .to_string(),
                ),
                "DATETIME" => Value::String(super::temporal::wall(
                    row.try_get::<PrimitiveDateTime, _>(i)
                        .map_err(decode_error)?,
                    ' ',
                )),
                // SQLx configures MySQL connections to UTC. TIMESTAMP is an
                // instant while DATETIME is a timezone-independent wall time.
                "TIMESTAMP" => Value::String(super::temporal::instant(
                    row.try_get::<OffsetDateTime, _>(i).map_err(decode_error)?,
                )),
                "JSON" => row.try_get::<Value, _>(i).map_err(decode_error)?,
                // Preserve exact fixed-point digits without a float round trip.
                "DECIMAL" | "ENUM" | "SET" => Value::String(
                    row.try_get_unchecked::<String, _>(i)
                        .map_err(decode_error)?,
                ),
                "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" => {
                    Value::from(row.try_get::<Vec<u8>, _>(i).map_err(decode_error)?)
                }
                _ => Value::String(row.try_get::<String, _>(i).map_err(decode_error)?),
            }
        };
        result.insert(column.name().to_owned(), value);
    }
    Ok(Value::Object(result))
}
