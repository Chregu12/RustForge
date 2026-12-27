use super::{BounceDisposition, BounceError, BounceEvent, BounceStore};
use async_trait::async_trait;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement, TransactionTrait};

/// Persistent, transactionally deduplicated bounce store for SQLite or PostgreSQL.
/// Instances on different workers can share the same database and account name.
pub struct SqlBounceStore {
    database: DatabaseConnection,
    account: String,
}

impl SqlBounceStore {
    /// Set up the three tables used to persist authenticated webhook tokens,
    /// normalized events, and recipient suppressions.
    pub async fn migrate(
        database: DatabaseConnection,
        account: impl Into<String>,
    ) -> Result<Self, BounceError> {
        let account = account.into();
        if account.is_empty()
            || account.len() > 128
            || !matches!(
                database.get_database_backend(),
                DbBackend::Postgres | DbBackend::Sqlite
            )
        {
            return Err(BounceError::Configuration);
        }
        let transaction = database.begin().await.map_err(store_error)?;
        for sql in [
            "CREATE TABLE IF NOT EXISTS rf_mail_webhook_receipts (
                account TEXT NOT NULL, token TEXT NOT NULL, payload TEXT NOT NULL,
                received_at BIGINT NOT NULL,
                PRIMARY KEY (account, token)
            )",
            "CREATE INDEX IF NOT EXISTS rf_mail_receipts_age_idx
                ON rf_mail_webhook_receipts (account, received_at)",
            "CREATE TABLE IF NOT EXISTS rf_mail_bounces (
                account TEXT NOT NULL, event_day BIGINT NOT NULL, event_id TEXT NOT NULL,
                data TEXT NOT NULL, PRIMARY KEY (account, event_day, event_id)
            )",
            "CREATE TABLE IF NOT EXISTS rf_mail_suppressions (
                account TEXT NOT NULL, mailbox TEXT NOT NULL,
                PRIMARY KEY (account, mailbox)
            )",
        ] {
            transaction
                .execute_unprepared(sql)
                .await
                .map_err(store_error)?;
        }
        transaction.commit().await.map_err(store_error)?;
        Ok(Self { database, account })
    }

    /// Remove old replay receipts without removing historical bounce events
    /// or address suppressions. Set the cutoff older than the maximum
    /// webhook age accepted by the handler.
    pub async fn prune_receipts_before(
        &self,
        cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, BounceError> {
        let result = self
            .database
            .execute_raw(Statement::from_sql_and_values(
                self.database.get_database_backend(),
                "DELETE FROM rf_mail_webhook_receipts WHERE account = $1 AND received_at < $2",
                [self.account.clone().into(), cutoff.timestamp().into()],
            ))
            .await
            .map_err(store_error)?;
        Ok(result.rows_affected())
    }

    /// Clear a suppression after an operator confirms the address can receive
    /// mail. Existing webhook receipts stay deduplicated.
    pub async fn clear_suppression(&self, recipient: &str) -> Result<bool, BounceError> {
        let mailbox = super::mailbox(recipient).ok_or(BounceError::InvalidPayload)?;
        let result = self
            .database
            .execute_raw(Statement::from_sql_and_values(
                self.database.get_database_backend(),
                "DELETE FROM rf_mail_suppressions WHERE account = $1 AND mailbox = $2",
                [self.account.clone().into(), mailbox.into()],
            ))
            .await
            .map_err(store_error)?;
        Ok(result.rows_affected() > 0)
    }
}

#[async_trait]
impl BounceStore for SqlBounceStore {
    async fn record(
        &self,
        token_digest: &str,
        payload_digest: &str,
        event: Option<&BounceEvent>,
    ) -> Result<BounceDisposition, BounceError> {
        let transaction = self.database.begin().await.map_err(store_error)?;
        let backend = transaction.get_database_backend();
        let receipt = transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO rf_mail_webhook_receipts (account, token, payload, received_at)
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                [
                    self.account.clone().into(),
                    token_digest.into(),
                    payload_digest.into(),
                    chrono::Utc::now().timestamp().into(),
                ],
            ))
            .await
            .map_err(store_error)?;
        if receipt.rows_affected() == 0 {
            let row = transaction.query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT payload FROM rf_mail_webhook_receipts WHERE account = $1 AND token = $2",
                [self.account.clone().into(), token_digest.into()],
            )).await.map_err(store_error)?.ok_or(BounceError::Storage)?;
            let existing: String = row.try_get("", "payload").map_err(store_error)?;
            transaction.commit().await.map_err(store_error)?;
            return if existing == payload_digest {
                Ok(BounceDisposition::Duplicate)
            } else {
                Err(BounceError::ReplayedToken)
            };
        }

        let mut disposition = BounceDisposition::Ignored;
        if let Some(bounce) = event {
            let day = (bounce.timestamp / 86_400.0).floor() as i64;
            let data = serde_json::to_string(bounce).map_err(|_| BounceError::InvalidPayload)?;
            let inserted = transaction
                .execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO rf_mail_bounces (account, event_day, event_id, data)
                 VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
                    [
                        self.account.clone().into(),
                        day.into(),
                        bounce.id.clone().into(),
                        data.into(),
                    ],
                ))
                .await
                .map_err(store_error)?;
            disposition = if inserted.rows_affected() == 0 {
                BounceDisposition::Duplicate
            } else {
                if bounce.suppresses_recipient() {
                    transaction
                        .execute_raw(Statement::from_sql_and_values(
                            backend,
                            "INSERT INTO rf_mail_suppressions (account, mailbox)
                         VALUES ($1, $2) ON CONFLICT DO NOTHING",
                            [self.account.clone().into(), bounce.recipient.clone().into()],
                        ))
                        .await
                        .map_err(store_error)?;
                }
                BounceDisposition::Recorded
            };
        }
        transaction.commit().await.map_err(store_error)?;
        Ok(disposition)
    }

    async fn is_suppressed(&self, recipient: &str) -> Result<bool, BounceError> {
        let mailbox = super::mailbox(recipient).ok_or(BounceError::InvalidPayload)?;
        self.database
            .query_one_raw(Statement::from_sql_and_values(
                self.database.get_database_backend(),
                "SELECT 1 FROM rf_mail_suppressions WHERE account = $1 AND mailbox = $2",
                [self.account.clone().into(), mailbox.into()],
            ))
            .await
            .map(|entry| entry.is_some())
            .map_err(store_error)
    }
}

fn store_error(_: impl std::fmt::Display) -> BounceError {
    BounceError::Storage
}
