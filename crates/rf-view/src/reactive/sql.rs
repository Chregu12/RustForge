use super::{Entry, ReactiveSession};
use axum::http::StatusCode;
use serde::{de::DeserializeOwned, Serialize};

const MAX_STATE_BYTES: usize = 64 * 1024;
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS rf_reactive_state (
    component TEXT NOT NULL,
    session_key TEXT NOT NULL,
    revision BIGINT NOT NULL,
    model TEXT NOT NULL,
    PRIMARY KEY (component, session_key)
)";

pub(super) struct SqlStore<M> {
    pool: Pool,
    namespace: String,
    encode: fn(&M) -> Result<String, StatusCode>,
    decode: fn(&str) -> Result<M, StatusCode>,
}

pub(super) enum Pool {
    #[cfg(feature = "reactive-sqlite")]
    Sqlite(sqlx::SqlitePool),
    #[cfg(feature = "reactive-postgres")]
    Postgres(sqlx::PgPool),
}

macro_rules! run {
    ($pool:expr, $query:expr, execute) => {{
        match $pool {
            #[cfg(feature = "reactive-sqlite")]
            Pool::Sqlite(pool) => $query
                .execute(pool)
                .await
                .map(|result| result.rows_affected())
                .map_err(database_error),
            #[cfg(feature = "reactive-postgres")]
            Pool::Postgres(pool) => $query
                .execute(pool)
                .await
                .map(|result| result.rows_affected())
                .map_err(database_error),
        }
    }};
    ($pool:expr, $query:expr, $method:ident) => {{
        match $pool {
            #[cfg(feature = "reactive-sqlite")]
            Pool::Sqlite(pool) => $query.$method(pool).await.map_err(database_error),
            #[cfg(feature = "reactive-postgres")]
            Pool::Postgres(pool) => $query.$method(pool).await.map_err(database_error),
        }
    }};
}

impl<M> SqlStore<M> {
    pub async fn initialize(pool: Pool, namespace: String) -> Result<Self, StatusCode>
    where
        M: Serialize + DeserializeOwned,
    {
        if namespace.is_empty()
            || namespace.len() > 128
            || !namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        match &pool {
            #[cfg(feature = "reactive-sqlite")]
            Pool::Sqlite(pool) => {
                sqlx::query(SCHEMA)
                    .execute(pool)
                    .await
                    .map_err(database_error)?;
            }
            #[cfg(feature = "reactive-postgres")]
            Pool::Postgres(pool) => {
                let mut transaction = pool.begin().await.map_err(database_error)?;
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(0x5246_5245_4143_5449_i64)
                    .execute(&mut *transaction)
                    .await
                    .map_err(database_error)?;
                sqlx::query(SCHEMA)
                    .execute(&mut *transaction)
                    .await
                    .map_err(database_error)?;
                transaction.commit().await.map_err(database_error)?;
            }
        }
        Ok(Self {
            pool,
            namespace,
            encode: |model| {
                let data =
                    serde_json::to_string(model).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                if data.len() > MAX_STATE_BYTES {
                    return Err(StatusCode::INSUFFICIENT_STORAGE);
                }
                Ok(data)
            },
            decode: |data| {
                if data.len() > MAX_STATE_BYTES {
                    return Err(StatusCode::INTERNAL_SERVER_ERROR);
                }
                serde_json::from_str(data).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
            },
        })
    }

    pub async fn load(&self, session: &ReactiveSession) -> Result<Option<Entry<M>>, StatusCode> {
        let result: Option<(i64, String)> = run!(
            &self.pool,
            sqlx::query_as(
                "SELECT revision, model FROM rf_reactive_state WHERE component = $1 AND session_key = $2",
            ).bind(&self.namespace).bind(&session.0),
            fetch_optional
        )?;
        result
            .map(|(revision, model)| {
                let revision =
                    u32::try_from(revision).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
                Ok(Entry {
                    revision,
                    model: (self.decode)(&model)?,
                })
            })
            .transpose()
    }

    pub async fn initialize_session(
        &self,
        session: &ReactiveSession,
        model: M,
    ) -> Result<(), StatusCode> {
        let model = (self.encode)(&model)?;
        run!(
            &self.pool,
            sqlx::query(
                "INSERT INTO rf_reactive_state (component, session_key, revision, model)
                 VALUES ($1, $2, 0, $3) ON CONFLICT (component, session_key) DO NOTHING",
            )
            .bind(&self.namespace)
            .bind(&session.0)
            .bind(&model),
            execute
        )?;
        Ok(())
    }

    pub async fn save(
        &self,
        session: &ReactiveSession,
        expected: u32,
        next: Entry<M>,
    ) -> Result<(), StatusCode> {
        let model = (self.encode)(&next.model)?;
        let changed = run!(
            &self.pool,
            sqlx::query(
                "UPDATE rf_reactive_state SET revision = $1, model = $2
                 WHERE component = $3 AND session_key = $4 AND revision = $5",
            )
            .bind(i64::from(next.revision))
            .bind(&model)
            .bind(&self.namespace)
            .bind(&session.0)
            .bind(i64::from(expected)),
            execute
        )?;
        if changed != 1 {
            return Err(StatusCode::CONFLICT);
        }
        Ok(())
    }

    pub async fn forget(&self, session: &ReactiveSession) -> Result<(), StatusCode> {
        run!(
            &self.pool,
            sqlx::query("DELETE FROM rf_reactive_state WHERE component = $1 AND session_key = $2")
                .bind(&self.namespace)
                .bind(&session.0),
            execute
        )?;
        Ok(())
    }

    pub async fn renew(
        &self,
        current: &ReactiveSession,
        next: &ReactiveSession,
    ) -> Result<bool, StatusCode> {
        let changed = run!(
            &self.pool,
            sqlx::query(
                "UPDATE rf_reactive_state SET session_key = $1, revision = revision + 1
                 WHERE component = $2 AND session_key = $3 AND revision < $4",
            )
            .bind(&next.0)
            .bind(&self.namespace)
            .bind(&current.0)
            .bind(i64::from(u32::MAX)),
            execute
        )?;
        Ok(changed == 1)
    }
}

fn database_error(error: sqlx::Error) -> StatusCode {
    if error
        .as_database_error()
        .is_some_and(sqlx::error::DatabaseError::is_unique_violation)
    {
        StatusCode::CONFLICT
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn shared_store_contract(left: SqlStore<u32>, right: SqlStore<u32>) {
        let original = ReactiveSession("old-session".into());
        let renewed = ReactiveSession("renewed-session".into());
        let occupied = ReactiveSession("already-mounted".into());

        left.initialize_session(&original, 2).await.unwrap();
        right.initialize_session(&original, 300).await.unwrap();
        right.initialize_session(&occupied, 9).await.unwrap();
        assert_eq!(left.load(&original).await.unwrap().unwrap().model, 2);
        assert_eq!(
            left.renew(&original, &occupied).await,
            Err(StatusCode::CONFLICT)
        );
        assert_eq!(right.load(&occupied).await.unwrap().unwrap().model, 9);

        let (left_result, right_result) = tokio::join!(
            left.save(
                &original,
                0,
                Entry {
                    model: 3,
                    revision: 1
                }
            ),
            right.save(
                &original,
                0,
                Entry {
                    model: 3,
                    revision: 1
                }
            ),
        );
        assert!(matches!(
            (left_result, right_result),
            (Ok(()), Err(StatusCode::CONFLICT)) | (Err(StatusCode::CONFLICT), Ok(()))
        ));
        assert!(right.renew(&original, &renewed).await.unwrap());
        assert!(!left.renew(&original, &renewed).await.unwrap());
        assert!(left.load(&original).await.unwrap().is_none());
        let saved = left.load(&renewed).await.unwrap().unwrap();
        assert_eq!((saved.revision, saved.model), (2, 3));
        assert_eq!(
            left.save(
                &original,
                1,
                Entry {
                    model: 99,
                    revision: 2
                }
            )
            .await,
            Err(StatusCode::CONFLICT)
        );
        left.forget(&renewed).await.unwrap();
        assert!(right.load(&renewed).await.unwrap().is_none());
    }

    #[cfg(feature = "reactive-sqlite")]
    #[tokio::test]
    async fn sqlite_checks_conflicts_renewal_and_revocation() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let left = SqlStore::initialize(Pool::Sqlite(pool.clone()), "counter".into())
            .await
            .unwrap();
        let right = SqlStore::initialize(Pool::Sqlite(pool), "counter".into())
            .await
            .unwrap();
        shared_store_contract(left, right).await;
    }

    #[cfg(feature = "reactive-postgres")]
    #[tokio::test]
    #[ignore = "requires a PostgreSQL test database"]
    async fn postgres_checks_conflicts_renewal_and_revocation() {
        let url =
            std::env::var("RF_VIEW_TEST_POSTGRES_URL").expect("set RF_VIEW_TEST_POSTGRES_URL");
        let admin = sqlx::PgPool::connect(&url).await.unwrap();
        let schema = format!("rf_reactive_test_{:016x}", rand::random::<u64>());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let path = format!("SET search_path TO {schema}");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .after_connect(move |connection, _| {
                let path = path.clone();
                Box::pin(async move {
                    sqlx::query(sqlx::AssertSqlSafe(path))
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect(&url)
            .await
            .unwrap();
        let (left, right) = tokio::join!(
            SqlStore::initialize(Pool::Postgres(pool.clone()), "counter".into()),
            SqlStore::initialize(Pool::Postgres(pool.clone()), "counter".into()),
        );
        shared_store_contract(left.unwrap(), right.unwrap()).await;
        pool.close().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&admin)
            .await
            .unwrap();
    }
}
