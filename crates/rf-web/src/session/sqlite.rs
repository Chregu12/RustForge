use sqlx::{SqliteExecutor, SqlitePool};

use super::driver::SessionResult;
use super::http_store::{
    serialization_error, storage_error, RequestSession, SaveOperation, SessionData, StoredSession,
};

#[derive(Clone)]
pub(crate) struct SqliteSessions {
    pool: SqlitePool,
    namespace: String,
}

impl SqliteSessions {
    pub(crate) async fn new(pool: SqlitePool, namespace: String) -> SessionResult<Self> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_web_sessions (
                namespace TEXT NOT NULL,
                id TEXT NOT NULL,
                data TEXT NOT NULL,
                revision INTEGER NOT NULL,
                expires_at INTEGER NOT NULL,
                PRIMARY KEY (namespace, id)
             )",
        )
        .execute(&pool)
        .await
        .map_err(storage_error)?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_web_sessions_expiry
             ON rf_web_sessions (namespace, expires_at)",
        )
        .execute(&pool)
        .await
        .map_err(storage_error)?;
        Ok(Self { pool, namespace })
    }

    // Check expiry with SQLite's statement clock, including after waiting for a write lock.
    pub(crate) async fn load(&self, id: &str) -> SessionResult<Option<StoredSession>> {
        let row = sqlx::query_as::<_, (String, i64, i64)>(
            "SELECT data, revision, expires_at FROM rf_web_sessions
             WHERE namespace = ? AND id = ?
               AND expires_at > CAST(unixepoch('subsec') * 1000 AS INTEGER)",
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
            SaveOperation::Touch => {
                let result = sqlx::query(
                    "UPDATE rf_web_sessions SET expires_at = MAX(expires_at, CAST(unixepoch('subsec') * 1000 + ? AS INTEGER))
                     WHERE namespace = ? AND id = ?
               AND expires_at > CAST(unixepoch('subsec') * 1000 AS INTEGER)",
                )
                .bind(idle_millis)
                .bind(&self.namespace)
                .bind(&session.id)
                                .execute(&self.pool)
                .await
                .map_err(storage_error)?;
                Ok(result.rows_affected() == 1)
            }
            SaveOperation::Update { revision } => {
                let data = serde_json::to_string(&session.data).map_err(serialization_error)?;
                let result = sqlx::query(
                    "UPDATE rf_web_sessions
                     SET data = ?, revision = revision + 1, expires_at = MAX(expires_at, CAST(unixepoch('subsec') * 1000 + ? AS INTEGER))
                     WHERE namespace = ? AND id = ?
               AND expires_at > CAST(unixepoch('subsec') * 1000 AS INTEGER) AND revision = ?",
                )
                .bind(data)
                .bind(idle_millis)
                .bind(&self.namespace)
                .bind(&session.id)
                                .bind(revision)
                .execute(&self.pool)
                .await
                .map_err(storage_error)?;
                Ok(result.rows_affected() == 1)
            }
            SaveOperation::Replace { id, revision } => {
                self.replace(&session, id, revision, idle_millis).await
            }
        }
    }

    async fn insert<'c>(
        &self,
        executor: impl SqliteExecutor<'c>,
        id: &str,
        data: &SessionData,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        let data = serde_json::to_string(data).map_err(serialization_error)?;
        let result = sqlx::query(
            "INSERT INTO rf_web_sessions (namespace, id, data, revision, expires_at)
             VALUES (?, ?, ?, 0, CAST(unixepoch('subsec') * 1000 + ? AS INTEGER))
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

    async fn replace(
        &self,
        session: &RequestSession,
        id: &str,
        revision: Option<i64>,
        idle_millis: i64,
    ) -> SessionResult<bool> {
        let mut transaction = self.pool.begin().await.map_err(storage_error)?;
        // Rotation compares the snapshot revision. Logout revokes the session even
        // if another worker has updated its contents since this request loaded it.
        let deleted = sqlx::query(
            "DELETE FROM rf_web_sessions
             WHERE namespace = ? AND id = ?
               AND expires_at > CAST(unixepoch('subsec') * 1000 AS INTEGER) AND (? IS NULL OR revision = ?)",
        )
        .bind(&self.namespace)
        .bind(id)
                .bind(revision)
        .bind(revision)
        .execute(&mut *transaction)
        .await
        .map_err(storage_error)?;
        if deleted.rows_affected() != 1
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
             WHERE namespace = ? AND expires_at <= CAST(unixepoch('subsec') * 1000 AS INTEGER)",
        )
        .bind(&self.namespace)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(result.rows_affected())
    }
}
