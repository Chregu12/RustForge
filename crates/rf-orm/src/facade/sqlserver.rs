//! Tiberius driver for native SQL Server queries and pinned transactions.

use super::db_manager::{InsertError, SelectFailure};
use deadpool::managed::{Manager, Metrics, Object, Pool, RecycleError, RecycleResult};
use rf_async_bridge::AsyncBridge;
use serde_json::{Map, Value};
use std::{future::Future, pin::Pin, time::Duration};
use tiberius::{error::Error, Client, ColumnData, Config, EncryptionLevel, Query, Row};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

type Connection = Client<Compat<TcpStream>>;
type Operation<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

struct ConnectionManager(Config);

impl Manager for ConnectionManager {
    type Type = Connection;
    type Error = Error;

    async fn create(&self) -> Result<Connection, Error> {
        let tcp = TcpStream::connect(self.0.get_addr()).await?;
        tcp.set_nodelay(true)?;
        Client::connect(self.0.clone(), tcp.compat_write()).await
    }

    async fn recycle(&self, connection: &mut Connection, _: &Metrics) -> RecycleResult<Error> {
        // Reset session-scoped settings before returning the connection to a
        // different request. A reset failure causes deadpool to discard it.
        statement(connection, "EXEC sys.sp_reset_connection")
            .await
            .map_err(RecycleError::Backend)
    }
}

#[derive(Clone)]
pub(super) struct Database {
    pool: Pool<ConnectionManager>,
    bridge: AsyncBridge,
}

pub(super) struct Session {
    database: Database,
    transaction: Option<Object<ConnectionManager>>,
}

impl Database {
    pub(super) fn connect(source: &str, lazy: bool) -> Result<Self, String> {
        let config = verified_tls_config(source)?;
        rf_tls::install_default_provider().map_err(|error| error.to_string())?;
        let timeout = Duration::from_secs(5);
        let pool = Pool::builder(ConnectionManager(config))
            .runtime(deadpool::Runtime::Tokio1)
            .max_size(5)
            .wait_timeout(Some(timeout))
            .create_timeout(Some(timeout))
            .recycle_timeout(Some(timeout))
            .build()
            .map_err(|_| "could not configure the SQL Server pool".to_owned())?;
        let bridge = AsyncBridge::new();
        if !lazy {
            let check = pool.clone();
            bridge
                .block_on(async move { check.get().await.map(drop) })
                .map_err(|_| "could not connect to SQL Server".to_owned())?;
        }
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
        sql: &str,
        values: &[Value],
    ) -> Result<Vec<Value>, SelectFailure> {
        let query = bind(sql, values).map_err(SelectFailure::Query)?;
        let pool = self.pool.clone();
        self.bridge.block_on(async move {
            let mut connection = pool
                .get()
                .await
                .map_err(|error| SelectFailure::Unavailable(error.to_string()))?;
            select(&mut connection, query)
                .await
                .map_err(SelectFailure::Query)
        })
    }

    pub(super) fn wipe_schema(&self, database: &str, schema: &str) -> Result<(), String> {
        if database.is_empty()
            || schema.is_empty()
            || ["master", "model", "msdb", "tempdb"]
                .iter()
                .any(|name| database.eq_ignore_ascii_case(name))
            || ["sys", "information_schema"]
                .iter()
                .any(|name| schema.eq_ignore_ascii_case(name))
        {
            return Err("SQL Server wipe requires a non-system database and schema".into());
        }
        let mut session = self.session();
        session.begin()?;
        let result = session.wipe_schema(database, schema);
        match result {
            Ok(()) => session.finish(true),
            Err(error) => {
                session.finish(false)?;
                Err(error)
            }
        }
    }
}

fn verified_tls_config(source: &str) -> Result<Config, String> {
    // Validate quoting before appending a property. Tiberius' ADO parser uses
    // the final value of each key, preserving quoted credentials and CA paths.
    let invalid = |_| "invalid SQL Server connection parameters".to_owned();
    Config::from_ado_string(source).map_err(invalid)?;
    let source = source.trim_end().trim_end_matches(';').trim_end();
    let mut config = Config::from_ado_string(&format!("{source};TrustServerCertificate=false"))
        .map_err(invalid)?;
    // TDS 7.x negotiates TLS only after a plaintext pre-login and cannot
    // use TLS 1.3 with SQL Server. Strict starts TLS before the first TDS
    // packet and advertises tds/8.0, even for a legacy ADO setting.
    config.encryption(EncryptionLevel::Strict);
    Ok(config)
}

impl super::db::DB {
    /// Inspect columns of a user table on the active SQL Server writer.
    ///
    /// Rows follow the table's column order. An absent or inaccessible table
    /// yields an empty result, according to the login's metadata visibility.
    pub fn sqlserver_columns(schema: &str, table: &str) -> Result<Vec<Value>, String> {
        if schema.is_empty() || table.is_empty() {
            return Err("SQL Server schema and table names are required".into());
        }
        if Self::driver_name() != "sqlserver" {
            return Err("SQL Server column inspection requires a SQL Server connection".into());
        }
        Self::select_from_write_connection(
            "SELECT c.name, ty.name AS type_name, c.max_length AS max_length_bytes,
                    c.precision, c.scale, c.is_nullable, c.is_identity,
                    c.is_computed, dc.definition AS default_definition
             FROM sys.tables AS t
             JOIN sys.schemas AS s ON s.schema_id = t.schema_id
             JOIN sys.columns AS c ON c.object_id = t.object_id
             JOIN sys.types AS ty ON ty.user_type_id = c.user_type_id
             LEFT JOIN sys.default_constraints AS dc ON dc.object_id = c.default_object_id
             WHERE s.name = ? AND t.name = ? AND t.is_ms_shipped = 0
             ORDER BY c.column_id",
            &[schema.into(), table.into()],
        )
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
            let mut connection = pool.get().await.map_err(|error| error.to_string())?;
            if let Err(error) = statement(&mut connection, "BEGIN TRANSACTION").await {
                drop(Object::take(connection));
                return Err(error.to_string());
            }
            Ok::<_, String>(connection)
        })?);
        Ok(())
    }

    pub(super) fn finish(&mut self, commit: bool) -> Result<(), String> {
        let mut connection = self.transaction.take().ok_or("no active transaction")?;
        self.database.bridge.block_on(async move {
            let sql = if commit {
                "IF XACT_STATE() <> 1 OR @@TRANCOUNT <> 1
                    THROW 50000, 'Cannot commit the SQL Server transaction', 1;
                 COMMIT TRANSACTION"
            } else {
                "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"
            };
            match statement(&mut connection, sql).await {
                Ok(()) => Ok(()),
                Err(error) => {
                    drop(Object::take(connection));
                    Err(error.to_string())
                }
            }
        })
    }

    pub(super) fn select(&mut self, sql: &str, values: &[Value]) -> Result<Vec<Value>, String> {
        let query = bind(sql, values)?;
        self.run(move |connection| Box::pin(select(connection, query)))?
    }

    pub(super) fn update(&mut self, sql: &str, values: &[Value]) -> Result<u64, String> {
        let query = bind(sql, values)?;
        self.run(move |connection| {
            Box::pin(async move {
                query
                    .execute(connection)
                    .await
                    .map(|result| result.total())
                    .map_err(|error| error.to_string())
            })
        })?
    }

    pub(super) fn insert_checked(
        &mut self,
        sql: &str,
        values: &[Value],
    ) -> Result<u64, InsertError> {
        let query = bind(
            &format!("{sql}\n; SELECT CAST(SCOPE_IDENTITY() AS BIGINT) AS rf_generated_id"),
            values,
        )?;
        self.run(move |connection| {
            Box::pin(async move {
                let result = query
                    .query(connection)
                    .await
                    .map_err(classify_insert_error)?;
                let results = result.into_results().await.map_err(classify_insert_error)?;
                let row = results.last().and_then(|rows| rows.first());
                row.and_then(|row| row.try_get::<i64, _>("rf_generated_id").ok().flatten())
                    .and_then(|id| u64::try_from(id).ok())
                    .ok_or_else(|| {
                        InsertError::Other(
                            "INSERT yielded no nonnegative SQL Server identity".into(),
                        )
                    })
            })
        })?
    }

    pub(super) fn statement(&mut self, sql: &str) -> Result<bool, String> {
        let sql = sql.to_owned();
        self.run(move |connection| {
            Box::pin(async move {
                statement(connection, &sql)
                    .await
                    .map(|_| true)
                    .map_err(|error| error.to_string())
            })
        })?
    }

    fn run<T: Send + 'static>(
        &mut self,
        operation: impl for<'a> FnOnce(&'a mut Connection) -> Operation<'a, T> + Send + 'static,
    ) -> Result<T, String> {
        if let Some(mut connection) = self.transaction.take() {
            let (result, connection) = self.database.bridge.block_on(async move {
                let result = operation(&mut connection).await;
                (result, connection)
            });
            self.transaction = Some(connection);
            Ok(result)
        } else {
            let pool = self.database.pool.clone();
            self.database.bridge.block_on(async move {
                let mut connection = pool.get().await.map_err(|error| error.to_string())?;
                Ok(operation(&mut connection).await)
            })
        }
    }

    fn wipe_schema(&mut self, database: &str, schema: &str) -> Result<(), String> {
        let active = self.select("SELECT DB_NAME() AS db", &[])?;
        if active.first().and_then(|row| row["db"].as_str()) != Some(database) {
            return Err("confirmed SQL Server database does not match this connection".into());
        }
        let named_schema = self.select(
            "SELECT name FROM sys.schemas WHERE name = ?",
            &[schema.into()],
        )?;
        if named_schema.first().and_then(|row| row["name"].as_str()) != Some(schema) {
            return Err("confirmed SQL Server schema does not exist".into());
        }
        let locked = self.select(
            "DECLARE @status INT;
             EXEC @status = sys.sp_getapplock @Resource = ?, @LockMode = 'Exclusive',
                  @LockOwner = 'Transaction', @LockTimeout = 5000;
             SELECT @status AS lock_status",
            &[format!("rf_orm_wipe:{schema}").into()],
        )?;
        if locked
            .first()
            .and_then(|row| row["lock_status"].as_i64())
            .is_none_or(|status| status < 0)
        {
            return Err("could not acquire the SQL Server schema wipe lock".into());
        }
        let tables = self.select(
            "SELECT t.name, t.temporal_type, t.is_filetable, t.is_memory_optimized
             FROM sys.tables AS t JOIN sys.schemas AS s ON s.schema_id = t.schema_id
             WHERE s.name = ? AND t.is_ms_shipped = 0",
            &[schema.into()],
        )?;
        if tables.iter().any(|row| {
            row["temporal_type"].as_u64() != Some(0)
                || row["is_filetable"].as_bool() != Some(false)
                || row["is_memory_optimized"].as_bool() != Some(false)
        }) {
            return Err("SQL Server wipe requires ordinary tables in the target schema".into());
        }
        let keys = self.select(
            "SELECT f.name, source_schema.name AS source_schema, source_table.name AS source_table
             FROM sys.foreign_keys AS f
             JOIN sys.tables AS source_table ON source_table.object_id = f.parent_object_id
             JOIN sys.schemas AS source_schema ON source_schema.schema_id = source_table.schema_id
             JOIN sys.tables AS target_table ON target_table.object_id = f.referenced_object_id
             JOIN sys.schemas AS target_schema ON target_schema.schema_id = target_table.schema_id
             WHERE target_schema.name = ?",
            &[schema.into()],
        )?;
        if keys
            .iter()
            .any(|row| row["source_schema"].as_str() != Some(schema))
        {
            return Err(
                "a SQL Server table outside the target schema references this schema".into(),
            );
        }
        let quoted_schema = identifier(schema);
        for key in keys {
            let constraint = identifier(string_cell(&key, "name")?);
            let table = identifier(string_cell(&key, "source_table")?);
            self.statement(&format!(
                "ALTER TABLE {quoted_schema}.{table} DROP CONSTRAINT {constraint}"
            ))?;
        }
        for row in tables {
            let table = identifier(string_cell(&row, "name")?);
            self.statement(&format!("DROP TABLE {quoted_schema}.{table}"))?;
        }
        Ok(())
    }
}

fn string_cell<'a>(row: &'a Value, field: &str) -> Result<&'a str, String> {
    row[field]
        .as_str()
        .ok_or_else(|| format!("missing SQL Server catalog column '{field}'"))
}

fn identifier(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

impl Drop for Session {
    fn drop(&mut self) {
        // A dropped request rolls back when the pinned TCP session closes.
        if let Some(connection) = self.transaction.take() {
            drop(Object::take(connection));
        }
    }
}

async fn statement(connection: &mut Connection, sql: &str) -> Result<(), Error> {
    connection.simple_query(sql).await?.into_results().await?;
    Ok(())
}

async fn select(connection: &mut Connection, query: Query<'_>) -> Result<Vec<Value>, String> {
    let rows = query
        .query(connection)
        .await
        .map_err(|error| error.to_string())?
        .into_first_result()
        .await
        .map_err(|error| error.to_string())?;
    rows.iter().map(decode_row).collect()
}

fn classify_insert_error(error: Error) -> InsertError {
    match error.code() {
        Some(2601 | 2627) => InsertError::Unique(error.to_string()),
        _ => InsertError::Other(error.to_string()),
    }
}

fn bind(sql: &str, values: &[Value]) -> Result<Query<'static>, String> {
    let (sql, placeholders) = super::sqlserver_sql::prepare(sql)?;
    if placeholders != 0 && placeholders != values.len() {
        return Err("SQL Server placeholder count does not match the bindings".into());
    }
    if values.len() > Query::MAX_PARAMETERS {
        return Err("SQL Server accepts at most 2100 parameters per statement".into());
    }
    let mut query = Query::new(sql);
    for value in values {
        match value {
            Value::Null => query.bind(None::<String>),
            Value::Bool(value) => query.bind(*value),
            Value::Number(value) if value.is_i64() || value.is_u64() => {
                query.bind(
                    value
                        .as_i64()
                        .ok_or("integer is outside the SQL Server BIGINT range")?,
                );
            }
            Value::Number(value) => {
                query.bind(value.as_f64().ok_or("invalid floating point parameter")?)
            }
            Value::String(value) => query.bind(value.clone()),
            value => query.bind(value.to_string()),
        }
    }
    Ok(query)
}

fn decode_row(row: &Row) -> Result<Value, String> {
    use time::{Date, OffsetDateTime, PrimitiveDateTime, Time};

    let mut output = Map::new();
    for (index, column) in row.columns().iter().enumerate() {
        let data = row
            .get_column_data(index)
            .map_err(|error| error.to_string())?;
        let decode = |error: Error| error.to_string();
        let value = match data {
            ColumnData::U8(value) => Value::from(*value),
            ColumnData::I16(value) => Value::from(*value),
            ColumnData::I32(value) => Value::from(*value),
            ColumnData::I64(value) => Value::from(*value),
            ColumnData::F32(value) => Value::from(*value),
            ColumnData::F64(value) => Value::from(*value),
            ColumnData::Bit(value) => Value::from(*value),
            ColumnData::String(value) => Value::from(value.as_deref()),
            ColumnData::Binary(value) => Value::from(value.as_deref().map(<[u8]>::to_vec)),
            ColumnData::Guid(value) => Value::from(value.as_ref().map(ToString::to_string)),
            ColumnData::Numeric(value) => Value::from(value.map(|number| {
                if number.scale() == 0 {
                    number.value().to_string()
                } else {
                    number.to_string()
                }
            })),
            ColumnData::Xml(value) => Value::from(value.as_ref().map(ToString::to_string)),
            ColumnData::DateTime(_) | ColumnData::DateTime2(_) | ColumnData::SmallDateTime(_) => {
                Value::from(
                    row.try_get::<PrimitiveDateTime, _>(index)
                        .map_err(decode)?
                        .map(|time| super::temporal::wall(time, 'T')),
                )
            }
            ColumnData::DateTimeOffset(_) => Value::from(
                row.try_get::<OffsetDateTime, _>(index)
                    .map_err(decode)?
                    .map(super::temporal::instant),
            ),
            ColumnData::Date(_) => Value::from(
                row.try_get::<Date, _>(index)
                    .map_err(decode)?
                    .map(|date| date.to_string()),
            ),
            ColumnData::Time(_) => Value::from(
                row.try_get::<Time, _>(index)
                    .map_err(decode)?
                    .map(super::temporal::clock),
            ),
        };
        output.insert(column.name().to_owned(), value);
    }
    Ok(Value::Object(output))
}

#[cfg(test)]
mod tests {
    #[test]
    fn ado_certificate_bypass_is_disabled_even_for_quoted_connection_fields() {
        let source = "Server=tcp:127.0.0.1,1433;Password='value;with;delimiters';\
                      TrustServerCertificate=true;";
        let mut config = super::verified_tls_config(source).unwrap();
        assert_eq!(config.get_addr(), "127.0.0.1:1433");
        // Tiberius refuses to configure trust anchors when bypass is enabled.
        config.trust_cert_ca("fixture-ca.pem");
    }

    use super::*;
    use tiberius::{numeric::Numeric, ColumnType};

    #[test]
    fn sqlserver_decodes_calendar_times_and_offsets_without_changing_wire_shapes() {
        use tiberius::ToSql;
        use time::macros::{date, datetime, time};

        static DAY: time::Date = date!(1899 - 12 - 31);
        static CLOCK: time::Time = time!(07:01:02.003);
        static WALL: time::PrimitiveDateTime = datetime!(1899-12-31 07:01:02.1234567);
        static INSTANT: time::OffsetDateTime = datetime!(2026-12-27 00:00:01.1234 -03:30);
        let row = Row::builder()
            .column("day", ColumnType::Daten, DAY.to_sql())
            .column("clock", ColumnType::Timen, CLOCK.to_sql())
            .column("wall", ColumnType::Datetime2, WALL.to_sql())
            .column("instant", ColumnType::DatetimeOffsetn, INSTANT.to_sql())
            .build();
        assert_eq!(
            decode_row(&row).unwrap(),
            serde_json::json!({
                "day": "1899-12-31",
                "clock": "07:01:02.003",
                "wall": "1899-12-31T07:01:02.123456700",
                "instant": "2026-12-27T00:00:01.123400-03:30",
            })
        );
    }

    #[test]
    fn sqlserver_decodes_exact_numeric_and_binary_values() {
        let row = Row::builder()
            .column("id", ColumnType::Int8, ColumnData::I64(Some(i64::MAX)))
            .column(
                "amount",
                ColumnType::Numericn,
                ColumnData::Numeric(Some(Numeric::new_with_scale(-125, 3))),
            )
            .column(
                "whole",
                ColumnType::Decimaln,
                ColumnData::Numeric(Some(Numeric::new_with_scale(123_456_789_123_456_789, 0))),
            )
            .column(
                "data",
                ColumnType::BigVarBin,
                ColumnData::Binary(Some(vec![0xff, 0x00].into())),
            )
            .column("name", ColumnType::NVarchar, ColumnData::String(None))
            .build();
        assert_eq!(
            decode_row(&row).unwrap(),
            serde_json::json!({
                "id": i64::MAX,
                "amount": "-0.125",
                "whole": "123456789123456789",
                "data": [255, 0],
                "name": null,
            })
        );
    }
}
