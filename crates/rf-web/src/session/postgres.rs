use sqlx::{PgExecutor, PgPool};

use super::driver::SessionResult;
use super::http_store::{
    serialization_error, storage_error, RequestSession, SaveOperation, SessionData, StoredSession,
};

// Serialize the initial table and index creation across replicas using this database.
const SCHEMA_LOCK: i64 = i64::from_be_bytes(*b"RFSESSIO");

#[derive(Clone)]
pub(crate) struct PostgresSessions {
    pool: PgPool,
    namespace: String,
}

impl PostgresSessions {
    pub(crate) async fn new(pool: PgPool, namespace: String) -> SessionResult<Self> {
        let mut transaction = pool.begin().await.map_err(storage_error)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(SCHEMA_LOCK)
            .execute(&mut *transaction)
            .await
            .map_err(storage_error)?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_web_sessions (
                namespace TEXT NOT NULL,
                id TEXT NOT NULL,
                data TEXT NOT NULL,
                revision BIGINT NOT NULL,
                expires_at TIMESTAMPTZ NOT NULL,
                PRIMARY KEY (namespace, id)
             )",
        )
        .execute(&mut *transaction)
        .await
        .map_err(storage_error)?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_web_sessions_expiry
             ON rf_web_sessions (namespace, expires_at)",
        )
        .execute(&mut *transaction)
        .await
        .map_err(storage_error)?;
        transaction.commit().await.map_err(storage_error)?;
        Ok(Self { pool, namespace })
    }

    pub(crate) async fn load(&self, id: &str) -> SessionResult<Option<StoredSession>> {
        let row = sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT data, revision, (EXTRACT(EPOCH FROM expires_at) * 1000)::bigint
             FROM rf_web_sessions
             WHERE namespace = $1 AND id = $2 AND expires_at > statement_timestamp()",
        )
        .bind(&self.namespace)
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;

        row.map(|(data, revision, expires_at)| {
            Ok(StoredSession {
                data: serde_json::from_str(&data).map_err(serialization_error)?,
                revision,
                expires_at,
            })
        })
        .transpose()
    }

    pub(crate) async fn save(
        &self,
        session: RequestSession,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        match session.operation() {
            SaveOperation::Create => {
                self.insert(&self.pool, &session.id, &session.data, idle_millis)
                    .await
            }
            SaveOperation::Touch => self.update(&session, None, idle_millis).await,
            SaveOperation::Update { revision } => {
                self.update(&session, Some(revision), idle_millis).await
            }
            SaveOperation::Replace { id, revision } => {
                self.replace(&session, id, revision, idle_millis).await
            }
        }
    }

    async fn insert<'c>(
        &self,
        executor: impl PgExecutor<'c>,
        id: &str,
        data: &SessionData,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        let data = serde_json::to_string(data).map_err(serialization_error)?;
        let result = sqlx::query(
            "INSERT INTO rf_web_sessions (namespace, id, data, revision, expires_at)
             VALUES ($1, $2, $3, 0, clock_timestamp() + $4::bigint * INTERVAL '1 millisecond')
             ON CONFLICT (namespace, id) DO NOTHING",
        )
        .bind(&self.namespace)
        .bind(id)
        .bind(data)
        .bind(idle_millis)
        .execute(executor)
        .await
        .map_err(storage_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn update(
        &self,
        session: &RequestSession,
        revision: Option<i64>,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        let data = revision
            .map(|_| serde_json::to_string(&session.data))
            .transpose()
            .map_err(serialization_error)?;
        // Evaluate the deadline after locking the row. Waiting behind a different
        // replica's write must not extend an already expired session.
        let result = sqlx::query(
            "WITH locked AS MATERIALIZED (
                SELECT id, revision, expires_at FROM rf_web_sessions
                WHERE namespace = $1 AND id = $2 FOR UPDATE
             )
             UPDATE rf_web_sessions AS session
             SET data = COALESCE($4, session.data),
                 revision = CASE WHEN $3::bigint IS NULL
                                 THEN session.revision ELSE session.revision + 1 END,
                 expires_at = GREATEST(session.expires_at,
                     clock_timestamp() + $5::bigint * INTERVAL '1 millisecond')
             FROM locked
             WHERE session.namespace = $1 AND session.id = locked.id
               AND locked.expires_at > clock_timestamp()
               AND ($3::bigint IS NULL OR locked.revision = $3)",
        )
        .bind(&self.namespace)
        .bind(&session.id)
        .bind(revision)
        .bind(data)
        .bind(idle_millis)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(result.rows_affected() == 1)
    }

    async fn replace(
        &self,
        session: &RequestSession,
        id: &str,
        revision: Option<i64>,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        let mut transaction = self.pool.begin().await.map_err(storage_error)?;
        // A missing revision signifies logout, which can revoke the session
        // after an intervening update from another replica.
        let removed = sqlx::query(
            "WITH locked AS MATERIALIZED (
                SELECT id, revision, expires_at FROM rf_web_sessions
                WHERE namespace = $1 AND id = $2 FOR UPDATE
             )
             DELETE FROM rf_web_sessions AS session USING locked
             WHERE session.namespace = $1 AND session.id = locked.id
               AND locked.expires_at > clock_timestamp()
               AND ($3::bigint IS NULL OR locked.revision = $3)",
        )
        .bind(&self.namespace)
        .bind(id)
        .bind(revision)
        .execute(&mut *transaction)
        .await
        .map_err(storage_error)?;

        if removed.rows_affected() != 1
            || !self
                .insert(&mut *transaction, &session.id, &session.data, idle_millis)
                .await?
        {
            transaction.rollback().await.map_err(storage_error)?;
            return Ok(false);
        }
        transaction.commit().await.map_err(storage_error)?;
        Ok(true)
    }

    pub(crate) async fn prune(&self) -> SessionResult<u64> {
        let result = sqlx::query(
            "DELETE FROM rf_web_sessions
             WHERE namespace = $1 AND expires_at <= statement_timestamp()",
        )
        .bind(&self.namespace)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(result.rows_affected())
    }
}
